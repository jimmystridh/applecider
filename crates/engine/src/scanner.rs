//! Fast-pass scan (design §4): one lstat per file; only empty files pay an
//! xattr read (orphan check). Classification here is advisory — the applesauce library re-decides at job
//! time and its SkipReason callbacks correct the catalog.

use crate::catalog::{now_nanos, Catalog, EntryRow};
use crate::events::Bus;
use crate::orphans::{self, ORPHANED_REASON};
use crate::protected::{ProtectedPaths, PROTECTED_REASON};
use crate::rules::EffectiveRules;
use crate::setapp::{SetappFolders, SymlinkTargets, SYMLINK_TARGET_REASON};
use crate::sysinfo::{self, SF_DATALESS};
use cider_ipc::{EntryState, Event, Root, RootStats};
use std::fs::Metadata;
use std::io;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const UPSERT_BATCH: usize = 4096;
const PROGRESS_EVERY: u64 = 5000;

/// Largest file the decmpfs format can represent (applesauce skips at u32::MAX).
const MAX_COMPRESSIBLE: u64 = u32::MAX as u64;

/// Why a walk entry was excluded by the safety layer.
const SAFETY_NONE: u8 = 0;
const SAFETY_PROTECTED: u8 = 1;
const SAFETY_DB_MARKER: u8 = 2;

/// Filled in on jwalk's worker threads, so directories are stat'ed in
/// parallel instead of one file at a time by the consumer.
#[derive(Debug, Default)]
struct WalkState {
    safety: u8,
    metadata: Option<Metadata>,
}

pub const DB_MARKER_REASON: &str = "inside a live database directory (LevelDB/SQLite markers)";

/// Directory listings containing these names are live transactional stores;
/// the whole directory is skipped as a unit (defense in depth — the primary
/// boundary is the protected-path layer).
pub fn is_db_marker(name: &str) -> bool {
    name == "CURRENT"
        || name == "LOCK"
        || name.starts_with("MANIFEST-")
        || name.ends_with(".ldb")
        || name.ends_with(".sst")
        || name.ends_with("-wal")
        || name.ends_with("-shm")
}

pub fn mtime_ns(metadata: &Metadata) -> i64 {
    metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec()
}

pub fn on_disk_size(metadata: &Metadata) -> u64 {
    let size = metadata.blocks() * 512;
    let block = metadata.st_blksize().max(1);
    size.div_ceil(block) * block
}

/// Join a catalog rel_path back onto the root; `""` is the root itself
/// (single-file roots).
pub fn abs_path(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

pub fn classify_file(
    metadata: &Metadata,
    included: bool,
    volume_supports_compression: bool,
) -> (EntryState, Option<&'static str>) {
    if !included {
        return (EntryState::Excluded, None);
    }
    if metadata.st_flags() & libc::UF_COMPRESSED != 0 {
        return (EntryState::Compressed, None);
    }
    if metadata.len() == 0 {
        return (EntryState::Wont, Some("empty file"));
    }
    if metadata.len() >= MAX_COMPRESSIBLE {
        return (EntryState::Wont, Some("file too large to compress (≥ 4 GiB)"));
    }
    if metadata.st_flags() & SF_DATALESS != 0 {
        return (EntryState::Wont, Some("not downloaded (iCloud placeholder)"));
    }
    if !volume_supports_compression {
        return (EntryState::Wont, Some("filesystem does not support compression"));
    }
    if metadata.nlink() > 1 {
        return (EntryState::Wont, Some("other hard links exist to file"));
    }
    (EntryState::Ready, None)
}

/// `classify_file` plus the one check that needs the path: an empty-looking
/// file may be a compressed file whose flag another app cleared.
fn classify_path(
    path: &Path,
    metadata: &Metadata,
    included: bool,
    volume_supports_compression: bool,
) -> (EntryState, Option<&'static str>) {
    let classified = classify_file(metadata, included, volume_supports_compression);
    if classified.0 == EntryState::Wont && orphans::is_orphaned(path, metadata) {
        return (EntryState::Error, Some(ORPHANED_REASON));
    }
    classified
}

/// Setapp symlink targets never become candidates (incident 2026-09-25).
pub fn demote_symlink_targets(
    catalog: &Catalog,
    root: &Root,
    targets: &SymlinkTargets,
) -> io::Result<usize> {
    if targets.is_empty() {
        return Ok(0);
    }
    let root_path = Path::new(&root.path);
    let rels: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            if target == root_path {
                Some(String::new())
            } else {
                rel_of(root_path, target)
            }
        })
        .collect();
    catalog
        .mark_ready_as_wont(root.id, &rels, SYMLINK_TARGET_REASON)
        .map_err(db_err)
}

/// Walk one directory subtree (or note a single-file root) and upsert what's
/// found under scan generation `scan_id`. `walk_path` must be the root itself
/// or a directory beneath it; rel paths are always computed against the root.
#[allow(clippy::too_many_arguments)]
fn walk_into(
    catalog: &Catalog,
    bus: &Bus,
    root: &Root,
    rules: &Arc<EffectiveRules>,
    protected: &ProtectedPaths,
    walk_path: &Path,
    volume_supports: bool,
    scan_id: i64,
    files_seen: &mut u64,
) -> io::Result<()> {
    let root_path = PathBuf::from(&root.path);
    let mut batch: Vec<EntryRow> = Vec::with_capacity(UPSERT_BATCH);

    let prune_root = root_path.clone();
    let walk_rules = Arc::clone(rules);
    // Only pay the per-entry protected comparison when protected paths can
    // actually appear under this walk.
    let walk_protected = if protected.within(walk_path).is_empty() {
        None
    } else {
        Some(protected.clone())
    };
    let walker = jwalk::WalkDirGeneric::<((), WalkState)>::new(walk_path).process_read_dir(
        move |_depth, _dir_path, _state, entries| {
            let has_db_markers = entries.iter().flatten().any(|entry| {
                !entry.file_type().is_dir() && is_db_marker(&entry.file_name().to_string_lossy())
            });
            for entry in entries.iter_mut().flatten() {
                if has_db_markers {
                    entry.client_state.safety = SAFETY_DB_MARKER;
                }
                if let Some(protected) = &walk_protected {
                    if protected.is_protected(&entry.path()) {
                        entry.client_state.safety = SAFETY_PROTECTED;
                    }
                }
                let file_type = entry.file_type();
                if file_type.is_dir() || file_type.is_file() {
                    entry.client_state.metadata = entry.metadata().ok();
                }
                if file_type.is_dir() {
                    let user_pruned = rel_of(&prune_root, &entry.path())
                        .is_some_and(|rel| walk_rules.prune_dir(&rel));
                    if user_pruned || entry.client_state.safety != SAFETY_NONE {
                        // Keep the dir row (it shows as Excluded) but don't
                        // descend into it.
                        entry.read_children_path = None;
                    }
                }
            }
        },
    );

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::debug!("scan: skipping unreadable entry: {e}");
                continue;
            }
        };
        let path = entry.path();
        let Some(rel) = rel_of(&root_path, &path) else {
            continue; // the root itself
        };
        let file_type = entry.file_type();
        if file_type.is_symlink() || (!file_type.is_dir() && !file_type.is_file()) {
            continue;
        }
        let safety = entry.client_state.safety;
        let safety_reason = match safety {
            SAFETY_PROTECTED => Some(PROTECTED_REASON),
            SAFETY_DB_MARKER => Some(DB_MARKER_REASON),
            _ => None,
        };
        let Some(metadata) = entry.client_state.metadata else {
            continue;
        };

        let row = if file_type.is_dir() {
            let excluded = safety != SAFETY_NONE || rules.prune_dir(&rel);
            EntryRow {
                rel_path: rel,
                is_dir: true,
                size: 0,
                mtime_ns: mtime_ns(&metadata),
                on_disk_size: 0,
                state: if excluded {
                    EntryState::Excluded
                } else {
                    EntryState::Ready
                },
                reason: safety_reason.map(str::to_owned),
            }
        } else {
            *files_seen += 1;
            if files_seen.is_multiple_of(PROGRESS_EVERY) {
                bus.publish(Event::ScanProgress {
                    root_id: root.id,
                    files_seen: *files_seen,
                });
            }
            if safety != SAFETY_NONE {
                EntryRow {
                    rel_path: rel,
                    is_dir: false,
                    size: metadata.len(),
                    mtime_ns: mtime_ns(&metadata),
                    on_disk_size: on_disk_size(&metadata),
                    state: EntryState::Excluded,
                    reason: safety_reason.map(str::to_owned),
                }
            } else {
                let included = rules.is_included(&rel);
                let (state, reason) = classify_path(&path, &metadata, included, volume_supports);
                EntryRow {
                    rel_path: rel,
                    is_dir: false,
                    size: metadata.len(),
                    mtime_ns: mtime_ns(&metadata),
                    on_disk_size: on_disk_size(&metadata),
                    state,
                    reason: reason.map(str::to_owned),
                }
            }
        };

        batch.push(row);
        if batch.len() >= UPSERT_BATCH {
            catalog
                .upsert_entries(root.id, &batch, scan_id)
                .map_err(db_err)?;
            batch.clear();
        }
    }

    if !batch.is_empty() {
        catalog
            .upsert_entries(root.id, &batch, scan_id)
            .map_err(db_err)?;
    }
    Ok(())
}

/// Full fast-pass rescan of a root. Replaces the root's entries (stale rows
/// are pruned by scan generation) and returns fresh aggregate stats.
pub fn scan_root(
    catalog: &Catalog,
    bus: &Bus,
    root: &Root,
    rules: &Arc<EffectiveRules>,
) -> io::Result<RootStats> {
    let root_path = PathBuf::from(&root.path);
    let root_meta = root_path.symlink_metadata()?;
    let volume_supports = sysinfo::volume_info(&root_path)
        .map(|v| v.supports_compression())
        .unwrap_or(false);
    let scan_id = now_nanos();

    bus.publish(Event::ScanStarted { root_id: root.id });
    let protected = ProtectedPaths::current()
        .unwrap_or_else(|| ProtectedPaths::from_home(Path::new("/nonexistent")));

    if root_meta.is_file() {
        let (state, reason) = if protected.is_protected(&root_path) {
            (EntryState::Excluded, Some(PROTECTED_REASON))
        } else {
            classify_path(&root_path, &root_meta, true, volume_supports)
        };
        let row = EntryRow {
            rel_path: String::new(),
            is_dir: false,
            size: root_meta.len(),
            mtime_ns: mtime_ns(&root_meta),
            on_disk_size: on_disk_size(&root_meta),
            state,
            reason: reason.map(str::to_owned),
        };
        catalog
            .upsert_entries(root.id, &[row], scan_id)
            .map_err(db_err)?;
    } else if protected.is_protected(&root_path) {
        // A pre-hardening root inside a protected path: neutralize everything.
        catalog
            .mark_prefix_excluded(root.id, "", PROTECTED_REASON)
            .map_err(db_err)?;
    } else {
        let mut files_seen: u64 = 0;
        walk_into(
            catalog,
            bus,
            root,
            rules,
            &protected,
            &root_path,
            volume_supports,
            scan_id,
            &mut files_seen,
        )?;
    }

    catalog.prune_stale_entries(root.id, scan_id).map_err(db_err)?;
    let targets = SetappFolders::current().symlink_targets(&root_path);
    demote_symlink_targets(catalog, root, &targets)?;

    let stats = catalog.root_stats(root.id).map_err(db_err)?;
    bus.publish(Event::ScanFinished {
        root_id: root.id,
        stats,
    });
    Ok(stats)
}

/// Incremental rescan (design §4 tier 2): only the given dirty directories
/// are walked; stale rows are pruned per-subtree. Directories that vanished
/// have their subtree rows removed.
pub fn scan_dirs(
    catalog: &Catalog,
    bus: &Bus,
    root: &Root,
    rules: &Arc<EffectiveRules>,
    dirs: &[PathBuf],
) -> io::Result<RootStats> {
    let root_path = PathBuf::from(&root.path);
    let volume_supports = sysinfo::volume_info(&root_path)
        .map(|v| v.supports_compression())
        .unwrap_or(false);
    let scan_id = now_nanos();

    bus.publish(Event::ScanStarted { root_id: root.id });
    let protected = ProtectedPaths::current()
        .unwrap_or_else(|| ProtectedPaths::from_home(Path::new("/nonexistent")));
    let mut files_seen: u64 = 0;

    for dir in dirs {
        if !dir.starts_with(&root_path) {
            continue;
        }
        if protected.is_protected(dir) {
            // Changes inside protected paths are none of our business; make
            // sure no stale rows under them stay eligible either.
            if let Some(prefix) = rel_of(&root_path, dir) {
                let _ = catalog.mark_prefix_excluded(root.id, &prefix, PROTECTED_REASON);
            }
            continue;
        }
        let Some(prefix) = rel_of(&root_path, dir) else {
            // The dirty dir is the root itself: full rescan semantics.
            walk_into(
                catalog,
                bus,
                root,
                rules,
                &protected,
                &root_path,
                volume_supports,
                scan_id,
                &mut files_seen,
            )?;
            catalog
                .prune_stale_entries(root.id, scan_id)
                .map_err(db_err)?;
            continue;
        };
        if dir.is_dir() {
            walk_into(
                catalog,
                bus,
                root,
                rules,
                &protected,
                dir,
                volume_supports,
                scan_id,
                &mut files_seen,
            )?;
        }
        // Walked entries carry the new scan_id; anything under the prefix
        // still on an older generation is gone (covers deleted dirs too).
        catalog
            .prune_stale_entries_under(root.id, &prefix, scan_id)
            .map_err(db_err)?;
    }
    // Whole bundles, not just the dirty dirs: a target's symlink usually
    // lives in a different directory than the target itself.
    let targets = SetappFolders::current().symlink_targets(&root_path);
    demote_symlink_targets(catalog, root, &targets)?;

    let stats = catalog.root_stats(root.id).map_err(db_err)?;
    bus.publish(Event::ScanFinished {
        root_id: root.id,
        stats,
    });
    Ok(stats)
}

/// Re-stat specific files after a work unit and update their catalog rows.
pub fn refresh_files<'a>(
    catalog: &Catalog,
    root: &Root,
    rel_paths: impl IntoIterator<Item = &'a str>,
) {
    let root_path = Path::new(&root.path);
    let compressed: Vec<(String, u64)> = rel_paths
        .into_iter()
        .filter_map(|rel| {
            // A missing file is pruned by the next full scan.
            let metadata = abs_path(root_path, rel).symlink_metadata().ok()?;
            compressed_size(&metadata).map(|size| (rel.to_owned(), size))
        })
        .collect();
    record_compressed(catalog, root, &compressed);
}

/// Re-stat every file under a directory work unit.
pub fn refresh_subtree(catalog: &Catalog, root: &Root, dir: &Path) {
    let root_path = Path::new(&root.path);
    let mut batch: Vec<(String, u64)> = Vec::new();
    for entry in jwalk::WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(rel) = rel_of(root_path, &entry.path()) else {
            continue;
        };
        if let Some(size) = entry.metadata().ok().as_ref().and_then(compressed_size) {
            batch.push((rel, size));
        }
        if batch.len() >= UPSERT_BATCH {
            record_compressed(catalog, root, &batch);
            batch.clear();
        }
    }
    record_compressed(catalog, root, &batch);
}

fn compressed_size(metadata: &Metadata) -> Option<u64> {
    (metadata.st_flags() & libc::UF_COMPRESSED != 0).then(|| on_disk_size(metadata))
}

fn record_compressed(catalog: &Catalog, root: &Root, files: &[(String, u64)]) {
    if let Err(e) = catalog.mark_compressed(root.id, files) {
        tracing::warn!("catalog refresh failed ({} files): {e}", files.len());
    }
}

fn rel_of(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let rel = rel.to_string_lossy();
    if rel.is_empty() {
        None
    } else {
        Some(rel.into_owned())
    }
}

fn db_err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use cider_ipc::{MatchKind, Rule, RuleAction, RootSettings};
    use std::fs;

    fn scan_fixture(rules: &[Rule]) -> (Catalog, Root, RootStats, tempfile::TempDir) {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::write(dir.path().join("small.txt"), vec![b'a'; 4096]).unwrap();
        fs::write(dir.path().join("empty"), b"").unwrap();
        fs::create_dir(dir.path().join("node_modules")).unwrap();
        fs::write(dir.path().join("node_modules/dep.js"), vec![b'x'; 100]).unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), vec![b'y'; 2048]).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(
                dir.path().to_str().unwrap(),
                "fixture",
                &RootSettings::default(),
            )
            .unwrap();
        let effective = Arc::new(EffectiveRules::new(rules).unwrap());
        let stats = scan_root(&catalog, &Bus::new(), &root, &effective).unwrap();
        (catalog, root, stats, dir)
    }

    #[test]
    fn classifies_ready_empty_and_excluded() {
        let rules = vec![Rule {
            pattern: "**/node_modules/**".into(),
            match_kind: MatchKind::Glob,
            action: RuleAction::Exclude,
        }];
        let (catalog, root, stats, _dir) = scan_fixture(&rules);

        assert_eq!(stats.files, 3, "dep.js pruned with its directory");
        assert_eq!(stats.ready_files, 2); // small.txt, src/main.rs
        assert_eq!(stats.wont_files, 1); // empty

        let candidates = catalog
            .candidate_files(root.id, EntryState::Ready)
            .unwrap();
        let rels: Vec<_> = candidates.iter().map(|c| c.rel_path.as_str()).collect();
        assert_eq!(rels, ["small.txt", "src/main.rs"]);
    }

    #[test]
    fn no_rules_scans_everything() {
        let (_catalog, _root, stats, _dir) = scan_fixture(&[]);
        assert_eq!(stats.files, 4);
        assert_eq!(stats.ready_files, 3);
    }

    #[test]
    fn hardlinks_marked_wont() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::write(dir.path().join("a"), vec![b'a'; 1000]).unwrap();
        fs::hard_link(dir.path().join("a"), dir.path().join("b")).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "hl", &RootSettings::default())
            .unwrap();
        let stats = scan_root(
            &catalog,
            &Bus::new(),
            &root,
            &Arc::new(EffectiveRules::empty()),
        )
        .unwrap();
        assert_eq!(stats.files, 2);
        assert_eq!(stats.wont_files, 2);
        assert_eq!(stats.ready_files, 0);
    }

    #[test]
    fn incremental_scan_updates_and_prunes_only_dirty_subtree() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::create_dir(dir.path().join("other")).unwrap();
        fs::write(dir.path().join("sub/a.txt"), vec![b'a'; 1000]).unwrap();
        fs::write(dir.path().join("sub/b.txt"), vec![b'b'; 1000]).unwrap();
        fs::write(dir.path().join("top.txt"), vec![b't'; 1000]).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "inc", &RootSettings::default())
            .unwrap();
        let rules = Arc::new(EffectiveRules::empty());
        let stats = scan_root(&catalog, &Bus::new(), &root, &rules).unwrap();
        assert_eq!(stats.files, 3);

        // Mutate: delete b, create c in the dirty dir; create d elsewhere
        // (its dir is NOT marked dirty, so the catalog must not see it).
        fs::remove_file(dir.path().join("sub/b.txt")).unwrap();
        fs::write(dir.path().join("sub/c.txt"), vec![b'c'; 1000]).unwrap();
        fs::write(dir.path().join("other/d.txt"), vec![b'd'; 1000]).unwrap();

        let stats = scan_dirs(
            &catalog,
            &Bus::new(),
            &root,
            &rules,
            &[dir.path().join("sub")],
        )
        .unwrap();
        assert_eq!(stats.files, 3, "a + c + top; b pruned, d unseen");

        let candidates = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        let rels: Vec<_> = candidates.iter().map(|c| c.rel_path.as_str()).collect();
        assert_eq!(rels, ["sub/a.txt", "sub/c.txt", "top.txt"]);

        // A dirty dir that vanished entirely drops its subtree.
        fs::remove_dir_all(dir.path().join("sub")).unwrap();
        let stats = scan_dirs(
            &catalog,
            &Bus::new(),
            &root,
            &rules,
            &[dir.path().join("sub")],
        )
        .unwrap();
        assert_eq!(stats.files, 1, "only top.txt remains");
    }

    /// Incident regression: a directory carrying live-database markers is
    /// skipped as a unit, and user include rules cannot bring it back.
    #[test]
    fn database_marker_dir_skipped_as_unit() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let db = dir.path().join("Sync Data/LevelDB");
        fs::create_dir_all(&db).unwrap();
        fs::write(db.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(db.join("MANIFEST-000001"), vec![b'm'; 4096]).unwrap();
        fs::write(db.join("000005.ldb"), vec![b'x'; 8192]).unwrap();
        fs::write(db.join("000287.log"), vec![b'l'; 8192]).unwrap();
        fs::write(dir.path().join("normal.txt"), vec![b'n'; 4096]).unwrap();
        // SQLite flavor too.
        let app = dir.path().join("app");
        fs::create_dir(&app).unwrap();
        fs::write(app.join("store.db"), vec![b'd'; 4096]).unwrap();
        fs::write(app.join("store.db-wal"), vec![b'w'; 4096]).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "db", &RootSettings::default())
            .unwrap();
        // A user include rule on a file inside the database dir must not
        // override the safety exclusion.
        let include_rule = vec![Rule {
            pattern: "Sync Data/LevelDB/000287.log".into(),
            match_kind: MatchKind::Path,
            action: RuleAction::Include,
        }];
        let rules = Arc::new(EffectiveRules::new(&include_rule).unwrap());
        let stats = scan_root(&catalog, &Bus::new(), &root, &rules).unwrap();

        assert_eq!(stats.ready_files, 1, "only normal.txt is eligible");
        let ready = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        assert_eq!(ready[0].rel_path, "normal.txt");
        // Everything in both database dirs is excluded, including the log the
        // include rule pointed at.
        let (entries, _) = catalog
            .query_entries(&cider_ipc::CatalogQueryParams {
                root_id: root.id,
                prefix: None,
                state: Some(EntryState::Excluded),
                cursor: None,
                limit: 100,
            })
            .unwrap();
        let excluded: Vec<_> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(excluded.contains(&"Sync Data/LevelDB/000287.log"));
        assert!(excluded.contains(&"Sync Data/LevelDB/000005.ldb"));
        assert!(excluded.contains(&"app/store.db"));
        assert!(entries
            .iter()
            .filter(|e| !e.is_dir)
            .all(|e| e.reason.as_deref() == Some(DB_MARKER_REASON)));
    }

    /// Incident 2026-09-25: a compressed file whose flag another app cleared
    /// reads as empty; it must surface as a repairable error, not "empty".
    #[test]
    fn orphaned_payload_is_an_error_not_an_empty_file() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let binary = dir.path().join("Foo");
        fs::write(&binary, vec![b'f'; 64 * 1024]).unwrap();
        orphans::tests::compress(&binary);
        orphans::tests::strip_compressed_flag(&binary);
        fs::write(dir.path().join("really-empty"), b"").unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "o", &RootSettings::default())
            .unwrap();
        let stats = scan_root(
            &catalog,
            &Bus::new(),
            &root,
            &Arc::new(EffectiveRules::empty()),
        )
        .unwrap();
        assert_eq!(stats.wont_files, 1, "only the genuinely empty file");
        assert_eq!(
            catalog
                .files_with_reason(root.id, EntryState::Error, ORPHANED_REASON)
                .unwrap(),
            ["Foo"]
        );
    }

    #[test]
    fn setapp_symlink_targets_are_demoted() {
        let (_dir, setapp) = crate::setapp::tests::setapp_fixture();
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(setapp.to_str().unwrap(), "setapp", &RootSettings::default())
            .unwrap();
        let rules = Arc::new(EffectiveRules::empty());
        let stats = scan_root(&catalog, &Bus::new(), &root, &rules).unwrap();
        assert_eq!(stats.ready_files, 3);

        let targets = SetappFolders::at(vec![setapp.clone()]).symlink_targets(&setapp);
        assert_eq!(demote_symlink_targets(&catalog, &root, &targets).unwrap(), 1);
        let ready = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        let ready: Vec<_> = ready.iter().map(|c| c.rel_path.as_str()).collect();
        assert_eq!(
            ready,
            [
                "Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Resources/Info.plist",
                "Tool.app/Contents/MacOS/Tool",
            ]
        );
        assert_eq!(
            catalog
                .files_with_reason(root.id, EntryState::Wont, SYMLINK_TARGET_REASON)
                .unwrap(),
            ["Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo"]
        );
    }

    #[test]
    fn single_file_root() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let file = dir.path().join("only.txt");
        fs::write(&file, vec![b'z'; 8192]).unwrap();

        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root(file.to_str().unwrap(), "only", &RootSettings::default())
            .unwrap();
        let stats = scan_root(
            &catalog,
            &Bus::new(),
            &root,
            &Arc::new(EffectiveRules::empty()),
        )
        .unwrap();
        assert_eq!(stats.files, 1);
        assert_eq!(stats.ready_files, 1);
        let candidates = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        assert_eq!(candidates[0].rel_path, "");
        assert_eq!(abs_path(Path::new(&root.path), ""), file);
    }
}
