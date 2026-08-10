//! Fast-pass scan (design §4): one lstat per file, no xattr reads.
//! Classification here is advisory — the applesauce library re-decides at job
//! time and its SkipReason callbacks correct the catalog.

use crate::catalog::{now_nanos, Catalog, EntryRow};
use crate::events::Bus;
use crate::rules::EffectiveRules;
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

/// Walk one directory subtree (or note a single-file root) and upsert what's
/// found under scan generation `scan_id`. `walk_path` must be the root itself
/// or a directory beneath it; rel paths are always computed against the root.
#[allow(clippy::too_many_arguments)]
fn walk_into(
    catalog: &Catalog,
    bus: &Bus,
    root: &Root,
    rules: &Arc<EffectiveRules>,
    walk_path: &Path,
    volume_supports: bool,
    scan_id: i64,
    files_seen: &mut u64,
) -> io::Result<()> {
    let root_path = PathBuf::from(&root.path);
    let mut batch: Vec<EntryRow> = Vec::with_capacity(UPSERT_BATCH);

    let prune_root = root_path.clone();
    let walk_rules = Arc::clone(rules);
    let walker = jwalk::WalkDir::new(walk_path).process_read_dir(
        move |_depth, _dir_path, _state, entries| {
            for entry in entries.iter_mut().flatten() {
                if entry.file_type().is_dir() {
                    if let Some(rel) = rel_of(&prune_root, &entry.path()) {
                        if walk_rules.prune_dir(&rel) {
                            // Keep the dir row (it shows as Excluded) but
                            // don't descend into it.
                            entry.read_children_path = None;
                        }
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
        let Ok(metadata) = entry.metadata() else {
            continue;
        };

        let row = if file_type.is_dir() {
            let excluded = rules.prune_dir(&rel);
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
                reason: None,
            }
        } else {
            *files_seen += 1;
            if files_seen.is_multiple_of(PROGRESS_EVERY) {
                bus.publish(Event::ScanProgress {
                    root_id: root.id,
                    files_seen: *files_seen,
                });
            }
            let included = rules.is_included(&rel);
            let (state, reason) = classify_file(&metadata, included, volume_supports);
            EntryRow {
                rel_path: rel,
                is_dir: false,
                size: metadata.len(),
                mtime_ns: mtime_ns(&metadata),
                on_disk_size: on_disk_size(&metadata),
                state,
                reason: reason.map(str::to_owned),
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

    if root_meta.is_file() {
        let (state, reason) = classify_file(&root_meta, true, volume_supports);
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
    } else {
        let mut files_seen: u64 = 0;
        walk_into(
            catalog,
            bus,
            root,
            rules,
            &root_path,
            volume_supports,
            scan_id,
            &mut files_seen,
        )?;
    }

    catalog.prune_stale_entries(root.id, scan_id).map_err(db_err)?;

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
    let mut files_seen: u64 = 0;

    for dir in dirs {
        if !dir.starts_with(&root_path) {
            continue;
        }
        let Some(prefix) = rel_of(&root_path, dir) else {
            // The dirty dir is the root itself: full rescan semantics.
            walk_into(
                catalog,
                bus,
                root,
                rules,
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
    for rel in rel_paths {
        let path = abs_path(root_path, rel);
        let Ok(metadata) = path.symlink_metadata() else {
            continue; // gone; next full scan prunes it
        };
        if metadata.st_flags() & libc::UF_COMPRESSED != 0 {
            let _ = catalog.update_entry_state(
                root.id,
                rel,
                EntryState::Compressed,
                None,
                Some(on_disk_size(&metadata)),
            );
        }
    }
}

/// Re-stat every file under a directory work unit.
pub fn refresh_subtree(catalog: &Catalog, root: &Root, dir: &Path) {
    let root_path = Path::new(&root.path);
    for entry in jwalk::WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(rel) = rel_of(root_path, &path) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.st_flags() & libc::UF_COMPRESSED != 0 {
            let _ = catalog.update_entry_state(
                root.id,
                &rel,
                EntryState::Compressed,
                None,
                Some(on_disk_size(&metadata)),
            );
        }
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
