//! Job execution (design §5): work units dispatched one library call at a
//! time, with pause/cancel checkpoints between calls. The EventBridge
//! implements the applesauce Progress/Task traits, feeding the UI event
//! stream and writing library verdicts back into the catalog.

use crate::catalog::{now_nanos, AuditRow, Catalog, INCOMPRESSIBLE_REASON};
use crate::events::Bus;
use crate::orphans::{self, ORPHANED_REASON};
use crate::planner::{self, WorkUnit};
use crate::protected::{ProtectedPaths, PROTECTED_REASON};
use crate::scanner;
use crate::setapp::{SetappFolders, SymlinkTargets, SYMLINK_TARGET_REASON};
use crate::sysinfo;
use applesauce::compressor::Kind;
use applesauce::progress::{Progress as ApProgress, SkipReason, Task as ApTask};
use cider_ipc::{
    Algorithm, EntryState, Event, JobOp, JobProgress, JobState, JobTrigger, Root, RunSummary,
};
use std::collections::HashSet;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Job control
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlState {
    Running,
    Paused,
    Cancelled,
}

#[derive(Debug)]
pub struct JobControl {
    state: Mutex<ControlState>,
    condvar: Condvar,
}

impl Default for JobControl {
    fn default() -> Self {
        Self {
            state: Mutex::new(ControlState::Running),
            condvar: Condvar::new(),
        }
    }
}

impl JobControl {
    pub fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        if *state == ControlState::Running {
            *state = ControlState::Paused;
        }
    }

    pub fn resume(&self) {
        let mut state = self.state.lock().unwrap();
        if *state == ControlState::Paused {
            *state = ControlState::Running;
        }
        self.condvar.notify_all();
    }

    pub fn cancel(&self) {
        *self.state.lock().unwrap() = ControlState::Cancelled;
        self.condvar.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.state.lock().unwrap() == ControlState::Cancelled
    }

    pub fn job_state(&self) -> JobState {
        match *self.state.lock().unwrap() {
            ControlState::Running => JobState::Running,
            ControlState::Paused => JobState::Paused,
            ControlState::Cancelled => JobState::Cancelled,
        }
    }

    /// Blocks while paused. Returns false when the job was cancelled.
    pub fn checkpoint(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        loop {
            match *state {
                ControlState::Running => return true,
                ControlState::Cancelled => return false,
                ControlState::Paused => state = self.condvar.wait(state).unwrap(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Progress bridge
// ---------------------------------------------------------------------------

struct BridgeShared {
    job_id: u64,
    run_id: i64,
    root_id: i64,
    root_path: PathBuf,
    catalog: Arc<Catalog>,
    bus: Bus,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    skipped: AtomicU64,
    errors: AtomicU64,
    /// Audit trail (incident P2): buffered rows, flushed per unit.
    audit: Mutex<Vec<AuditRow>>,
    /// Target algorithm recorded on replacement rows (None for decompress).
    audit_algorithm: Option<String>,
    /// Paths open somewhere on the system, refreshed periodically by the
    /// executor. None = snapshot unavailable.
    open_files: RwLock<Option<Arc<HashSet<PathBuf>>>>,
}

impl BridgeShared {
    fn new(
        job_id: u64,
        run_id: i64,
        root: &Root,
        catalog: &Arc<Catalog>,
        bus: &Bus,
        audit_algorithm: Option<String>,
    ) -> Self {
        Self {
            job_id,
            run_id,
            root_id: root.id,
            root_path: PathBuf::from(&root.path),
            catalog: Arc::clone(catalog),
            bus: bus.clone(),
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            audit: Mutex::new(Vec::new()),
            audit_algorithm,
            open_files: RwLock::new(None),
        }
    }

    fn push_audit(&self, row: AuditRow) {
        self.audit.lock().unwrap().push(row);
    }

    fn flush_audit(&self) {
        let rows: Vec<AuditRow> = std::mem::take(&mut *self.audit.lock().unwrap());
        if let Err(e) = self.catalog.insert_audit_batch(&rows) {
            tracing::warn!("audit flush failed ({} rows): {e}", rows.len());
        }
    }

    fn audit_row(&self, path: &Path, action: &'static str) -> AuditRow {
        AuditRow {
            run_id: self.run_id,
            root_id: Some(self.root_id),
            path: path.to_string_lossy().into_owned(),
            action,
            reason: None,
            old_inode: None,
            new_inode: None,
            size: None,
            algorithm: self.audit_algorithm.clone(),
            db_marker: path
                .file_name()
                .is_some_and(|n| scanner::is_db_marker(&n.to_string_lossy())),
            open_at_preflight: self
                .open_files
                .read()
                .unwrap()
                .as_ref()
                .map(|open| open.contains(path)),
        }
    }
}

impl BridgeShared {
    fn rel(&self, path: &Path) -> Option<String> {
        if path == self.root_path {
            return Some(String::new());
        }
        path.strip_prefix(&self.root_path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn mark_entry(&self, path: &Path, state: EntryState, reason: Option<&str>) {
        if let Some(rel) = self.rel(path) {
            let _ = self
                .catalog
                .update_entry_state(self.root_id, &rel, state, reason, None);
        }
    }

    fn apply_skip(&self, path: &Path, why: &SkipReason) {
        match why {
            SkipReason::AlreadyCompressed => {
                self.mark_entry(path, EntryState::Compressed, None);
            }
            SkipReason::NotFile | SkipReason::NotCompressed => {}
            SkipReason::EmptyFile => {
                self.mark_entry(path, EntryState::Wont, Some("empty file"));
            }
            SkipReason::TooLarge(_) => {
                self.mark_entry(
                    path,
                    EntryState::Wont,
                    Some("file too large to compress (≥ 4 GiB)"),
                );
            }
            SkipReason::ReadError(e) => {
                self.mark_entry(path, EntryState::Error, Some(&format!("read error: {e}")));
            }
            SkipReason::ZfsFilesystem | SkipReason::FsNotSupported => {
                self.mark_entry(
                    path,
                    EntryState::Wont,
                    Some("filesystem does not support compression"),
                );
            }
            SkipReason::HasRequiredXattr => {
                self.mark_entry(
                    path,
                    EntryState::Wont,
                    Some("compression xattrs already present"),
                );
            }
            SkipReason::HardLink => {
                self.mark_entry(path, EntryState::Wont, Some("other hard links exist to file"));
            }
        }
    }
}

/// Implements the applesauce `Progress` trait; handed by reference to
/// `recursive_compress` / `recursive_decompress` for each work unit.
pub struct EventBridge {
    shared: Arc<BridgeShared>,
}

impl ApProgress for EventBridge {
    type Task = FileTask;

    fn error(&self, path: &Path, message: &str) {
        self.shared.errors.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .shared
            .catalog
            .insert_run_error(self.shared.run_id, &path.to_string_lossy(), message);
        self.shared
            .mark_entry(path, EntryState::Error, Some(message));
        let mut row = self.shared.audit_row(path, "error");
        row.reason = Some(message.to_owned());
        row.old_inode = path.symlink_metadata().ok().map(|m| m.ino());
        self.shared.push_audit(row);
        self.shared.bus.publish(Event::JobError {
            job_id: self.shared.job_id,
            path: Some(path.to_string_lossy().into_owned()),
            message: message.to_owned(),
        });
    }

    fn file_skipped(&self, path: &Path, why: SkipReason) {
        self.shared.skipped.fetch_add(1, Ordering::Relaxed);
        self.shared.apply_skip(path, &why);
        self.shared.bus.publish(Event::FileSkipped {
            job_id: self.shared.job_id,
            path: path.to_string_lossy().into_owned(),
            reason: why.to_string(),
        });
    }

    fn file_task(&self, path: &Path, size: u64) -> FileTask {
        self.shared.bus.publish(Event::FileStarted {
            job_id: self.shared.job_id,
            path: path.to_string_lossy().into_owned(),
            size,
        });
        // Preflight capture for the audit trail: the inode about to be
        // replaced, and whether anything currently holds the file open.
        let old_inode = path.symlink_metadata().ok().map(|m| m.ino());
        FileTask {
            shared: Arc::clone(&self.shared),
            path: path.to_path_buf(),
            size,
            old_inode,
            done: AtomicU64::new(0),
            last_emitted: AtomicU64::new(0),
        }
    }
}

/// Per-file progress handle created by the library for every file it touches.
pub struct FileTask {
    shared: Arc<BridgeShared>,
    path: PathBuf,
    size: u64,
    old_inode: Option<u64>,
    done: AtomicU64,
    last_emitted: AtomicU64,
}

impl ApTask for FileTask {
    fn increment(&self, amt: u64) {
        let done = self.done.fetch_add(amt, Ordering::Relaxed) + amt;
        self.shared.bytes_done.fetch_add(amt, Ordering::Relaxed);

        // Coalesce: emit at most every 1/8th of the file or 4 MiB, whichever
        // is larger (design: ≤ 30 Hz per file crossing the IPC boundary).
        let step = (self.size / 8).max(4 * 1024 * 1024);
        let last = self.last_emitted.load(Ordering::Relaxed);
        if done >= last + step && self
            .last_emitted
            .compare_exchange(last, done, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            self.shared.bus.publish(Event::FileProgress {
                job_id: self.shared.job_id,
                path: self.path.to_string_lossy().into_owned(),
                done,
                size: self.size,
            });
        }
    }

    fn error(&self, message: &str) {
        self.shared.errors.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .shared
            .catalog
            .insert_run_error(self.shared.run_id, &self.path.to_string_lossy(), message);
        self.shared
            .mark_entry(&self.path, EntryState::Error, Some(message));
        let mut row = self.shared.audit_row(&self.path, "error");
        row.reason = Some(message.to_owned());
        row.old_inode = self.old_inode;
        row.size = Some(self.size);
        self.shared.push_audit(row);
        self.shared.bus.publish(Event::JobError {
            job_id: self.shared.job_id,
            path: Some(self.path.to_string_lossy().into_owned()),
            message: message.to_owned(),
        });
    }

    fn not_compressible_enough(&self, path: &Path) {
        self.shared.skipped.fetch_add(1, Ordering::Relaxed);
        self.shared.mark_entry(
            path,
            EntryState::Wont,
            Some(INCOMPRESSIBLE_REASON),
        );
        self.shared.bus.publish(Event::FileSkipped {
            job_id: self.shared.job_id,
            path: path.to_string_lossy().into_owned(),
            reason: "not compressible enough".to_owned(),
        });
    }
}

impl Drop for FileTask {
    fn drop(&mut self) {
        self.shared.files_done.fetch_add(1, Ordering::Relaxed);
        // Replacement detection: applesauce renames a new inode over the
        // path on success; a changed inode is the definitive audit signal.
        if let Ok(metadata) = self.path.symlink_metadata() {
            let new_inode = metadata.ino();
            if self.old_inode.is_some() && self.old_inode != Some(new_inode) {
                let mut row = self.shared.audit_row(&self.path, "replaced");
                row.old_inode = self.old_inode;
                row.new_inode = Some(new_inode);
                row.size = Some(self.size);
                self.shared.push_audit(row);
            }
        }
        self.shared.bus.publish(Event::FileDone {
            job_id: self.shared.job_id,
            path: self.path.to_string_lossy().into_owned(),
        });
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn kind_of(algorithm: Algorithm) -> Kind {
    match algorithm {
        Algorithm::Lzfse => Kind::Lzfse,
        Algorithm::Zlib => Kind::Zlib,
        Algorithm::Lzvn => Kind::Lzvn,
    }
}

/// Drop protected paths and Setapp symlink targets from a work unit before it
/// reaches the library. Dropped paths are recorded in the catalog and
/// surfaced as skips. Returns None when nothing in the unit may proceed.
fn sanitize_unit(
    unit: WorkUnit,
    protected: &ProtectedPaths,
    symlink_targets: &SymlinkTargets,
    shared: &Arc<BridgeShared>,
) -> Option<WorkUnit> {
    let report_dropped = |path: &Path, state: EntryState, reason: &str| {
        shared.skipped.fetch_add(1, Ordering::Relaxed);
        shared.mark_entry(path, state, Some(reason));
        let mut row = shared.audit_row(path, "skipped");
        row.reason = Some(reason.to_owned());
        row.old_inode = path.symlink_metadata().ok().map(|m| m.ino());
        shared.push_audit(row);
        shared.bus.publish(Event::FileSkipped {
            job_id: shared.job_id,
            path: path.to_string_lossy().into_owned(),
            reason: reason.to_owned(),
        });
        tracing::warn!("{reason}: reached the executor and was dropped: {}", path.display());
    };
    let drop_protected = |path: &Path| report_dropped(path, EntryState::Excluded, PROTECTED_REASON);
    let drop_target = |path: &Path| report_dropped(path, EntryState::Wont, SYMLINK_TARGET_REASON);

    match unit {
        WorkUnit::Dir(ref dir) => {
            if protected.is_protected(dir) || !protected.within(dir).is_empty() {
                drop_protected(dir);
                None
            } else if symlink_targets.any_within(dir) {
                symlink_targets
                    .iter()
                    .filter(|target| target.starts_with(dir))
                    .for_each(drop_target);
                None
            } else {
                Some(unit)
            }
        }
        WorkUnit::Files(mut paths) => {
            paths.retain(|path| {
                if protected.is_protected(path) {
                    drop_protected(path);
                    return false;
                }
                true
            });
            paths.retain(|path| {
                if symlink_targets.contains(path) {
                    drop_target(path);
                    return false;
                }
                true
            });
            (!paths.is_empty()).then_some(WorkUnit::Files(paths))
        }
    }
}

/// Undo other apps' damage before new work (incident 2026-09-25): restore
/// orphaned payloads, then decompress Setapp symlink targets so SetappAgent's
/// next pass has no compression flag to strip.
fn repair(
    compressor: &mut applesauce::FileCompressor,
    bridge: &EventBridge,
    verify: bool,
    orphaned: &[String],
    symlink_targets: &SymlinkTargets,
) {
    let shared = &bridge.shared;
    for rel in orphaned {
        let path = scanner::abs_path(&shared.root_path, rel);
        match orphans::restore(&path) {
            Ok(size) => {
                tracing::warn!(
                    "restored the compression flag another app cleared ({size} bytes): {}",
                    path.display()
                );
                let on_disk = path.symlink_metadata().ok().map(|m| scanner::on_disk_size(&m));
                let _ = shared.catalog.update_entry_state(
                    shared.root_id,
                    rel,
                    EntryState::Compressed,
                    None,
                    on_disk,
                );
            }
            Err(e) => bridge.error(&path, &format!("cannot restore compression flag: {e}")),
        }
    }

    let at_risk: Vec<&Path> = symlink_targets.iter().filter(|p| is_compressed(p)).collect();
    if at_risk.is_empty() {
        return;
    }
    tracing::warn!("decompressing {} Setapp symlink target(s)", at_risk.len());
    compressor.recursive_decompress(at_risk.iter().copied(), false, bridge, verify);
    for path in at_risk {
        if !is_compressed(path) {
            shared.mark_entry(path, EntryState::Wont, Some(SYMLINK_TARGET_REASON));
        }
    }
}

fn is_compressed(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.st_flags() & libc::UF_COMPRESSED != 0)
}

/// Run a compress/decompress/migrate job for a root. Blocking; called from
/// the engine's single worker thread. Returns the terminal state and summary.
///
#[allow(clippy::too_many_arguments)]
/// `scan_scope`: `None` = full fast-pass rescan; `Some(dirs)` = incremental
/// rescan of just those dirty subtrees (`Some(empty)` = catalog is current).
pub fn execute(
    catalog: &Arc<Catalog>,
    bus: &Bus,
    job_id: u64,
    op: JobOp,
    trigger: JobTrigger,
    root: &Root,
    scan_scope: Option<Vec<PathBuf>>,
    control: &Arc<JobControl>,
) -> (JobState, RunSummary) {
    let root_path = PathBuf::from(&root.path);
    let incremental = scan_scope.is_some();

    // 1. Fast-pass scan (full or dirty-subtrees-only): the sweep's discovery
    // step. Stored user rules merge with the built-in safety exclusions.
    let stored_rules = catalog.get_rules(root.id).unwrap_or_default();
    let rules = Arc::new(crate::rules::effective_for(&root_path, &stored_rules));
    let scan_result = match &scan_scope {
        None => scanner::scan_root(catalog, bus, root, &rules).map(|_| ()),
        Some(dirs) if dirs.is_empty() => Ok(()), // nothing changed since last sweep
        Some(dirs) => scanner::scan_dirs(catalog, bus, root, &rules, dirs).map(|_| ()),
    };
    if let Err(e) = scan_result {
        let summary = RunSummary::default();
        bus.publish(Event::JobError {
            job_id,
            path: None,
            message: format!("scan failed: {e}"),
        });
        bus.publish(Event::JobFinished {
            job_id,
            state: JobState::Failed,
            summary,
        });
        return (JobState::Failed, summary);
    }

    // 2. Plan work units from the catalog.
    let candidate_state = match op {
        JobOp::Compress => EntryState::Ready,
        JobOp::Decompress | JobOp::Migrate => EntryState::Compressed,
        JobOp::Measure => unreachable!("measure jobs don't go through execute()"),
    };
    let protected = ProtectedPaths::current()
        .unwrap_or_else(|| ProtectedPaths::from_home(Path::new("/nonexistent")));
    let symlink_targets = SetappFolders::current().symlink_targets(&root_path);
    let orphaned = catalog
        .files_with_reason(root.id, EntryState::Error, ORPHANED_REASON)
        .unwrap_or_default();
    let needs_repair = !orphaned.is_empty() || symlink_targets.iter().any(is_compressed);
    let candidates = catalog
        .candidate_files(root.id, candidate_state)
        .unwrap_or_default();
    let quiet_cutoff = now_nanos() - (root.settings.quiet_window_secs as i64) * 1_000_000_000;
    let plan = match op {
        // Migration needs exact per-unit byte accounting for the free-space
        // preflight, so it always uses explicit file batches.
        JobOp::Migrate => planner::plan_file_batches(&root_path, &candidates, &rules, quiet_cutoff),
        _ => {
            let count_by_directory = op == JobOp::Compress
                && !candidates.is_empty()
                && rules.allows_directory_units();
            let incompressible = if count_by_directory {
                catalog
                    .incompressible_by_top_dir(root.id)
                    .unwrap_or_default()
            } else {
                Default::default()
            };
            planner::plan(
                &root_path,
                &candidates,
                &rules,
                &protected,
                &symlink_targets,
                &incompressible,
                quiet_cutoff,
            )
        }
    };

    drop(candidates);

    // Incremental sweeps that found nothing to do finish quietly — no run
    // record, no snapshot — so continuous mode doesn't fill History with
    // zero-file runs (its own compression writes re-dirty watched dirs once).
    if incremental && plan.units.is_empty() && !needs_repair {
        let summary = RunSummary::default();
        bus.publish(Event::JobFinished {
            job_id,
            state: JobState::Finished,
            summary,
        });
        return (JobState::Finished, summary);
    }

    // 3. Run units through the library, checkpointing between them.
    let run_id = catalog.insert_run(Some(root.id), trigger).unwrap_or(0);
    let audit_algorithm = match op {
        JobOp::Compress | JobOp::Migrate => Some(
            match root.settings.algorithm {
                Algorithm::Lzfse => "lzfse",
                Algorithm::Zlib => "zlib",
                Algorithm::Lzvn => "lzvn",
            }
            .to_owned(),
        ),
        _ => None,
    };
    let shared = Arc::new(BridgeShared::new(
        job_id,
        run_id,
        root,
        catalog,
        bus,
        audit_algorithm,
    ));
    let bridge = EventBridge {
        shared: Arc::clone(&shared),
    };
    // Repairs decompress, whatever the job's op: their audit rows carry no
    // target algorithm.
    let repair_bridge = EventBridge {
        shared: Arc::new(BridgeShared::new(job_id, run_id, root, catalog, bus, None)),
    };

    let mut summary = RunSummary {
        run_id,
        ..Default::default()
    };
    let mut compressor = applesauce::FileCompressor::new();
    let kind = kind_of(root.settings.algorithm);
    let mut cancelled = false;

    /// Free headroom demanded beyond a migration unit's logical size.
    const MIGRATE_FREE_MARGIN: u64 = 1 << 30;
    /// Open-file snapshots older than this are refreshed between units.
    const OPEN_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(30);

    let mut open_snapshot_taken: Option<Instant> = None;

    if needs_repair && control.checkpoint() {
        *repair_bridge.shared.open_files.write().unwrap() =
            sysinfo::open_file_paths().map(Arc::new);
        repair(
            &mut compressor,
            &repair_bridge,
            root.settings.verify,
            &orphaned,
            &symlink_targets,
        );
        repair_bridge.shared.flush_audit();
    }

    for unit in plan.units {
        if !control.checkpoint() {
            cancelled = true;
            break;
        }
        // Keep the audit trail's open-at-preflight signal reasonably fresh
        // without paying the process walk on every unit.
        if open_snapshot_taken.is_none_or(|t| t.elapsed() >= OPEN_SNAPSHOT_MAX_AGE) {
            *shared.open_files.write().unwrap() = sysinfo::open_file_paths().map(Arc::new);
            open_snapshot_taken = Some(Instant::now());
        }
        // Final safety gate (incident 2026-08-10): no protected path may
        // reach the library, no matter what the catalog or planner said.
        // This is what makes stale catalog rows and future scanner
        // regressions harmless.
        let unit = match sanitize_unit(unit, &protected, &symlink_targets, &shared) {
            Some(unit) => unit,
            None => continue, // entire unit was protected
        };
        let unit = &unit;
        match op {
            JobOp::Compress | JobOp::Decompress => {
                let stats = match op {
                    JobOp::Compress => compressor.recursive_compress(
                        unit.paths(),
                        kind,
                        root.settings.min_ratio,
                        root.settings.zlib_level,
                        &bridge,
                        root.settings.verify,
                    ),
                    _ => compressor.recursive_decompress(
                        unit.paths(),
                        false,
                        &bridge,
                        root.settings.verify,
                    ),
                };
                summary.files_seen += stats.files.load(Ordering::Relaxed);
                summary.bytes_logical += stats.total_file_sizes.load(Ordering::Relaxed);
                summary.bytes_before += stats.compressed_size_start.load(Ordering::Relaxed);
                summary.bytes_after += stats.compressed_size_final.load(Ordering::Relaxed);
                let start = stats.compressed_file_count_start.load(Ordering::Relaxed);
                let end = stats.compressed_file_count_final.load(Ordering::Relaxed);
                if op == JobOp::Compress {
                    summary.files_compressed += end.saturating_sub(start);
                } else {
                    summary.files_compressed += start.saturating_sub(end);
                }
            }
            JobOp::Migrate => {
                // Preflight: this unit's files exist decompressed on disk for
                // a moment; require headroom before touching anything.
                let unit_logical = unit.logical_bytes_hint();
                let free = sysinfo::volume_info(&root_path)
                    .map(|v| v.free_bytes)
                    .unwrap_or(0);
                if free < unit_logical + MIGRATE_FREE_MARGIN {
                    bus.publish(Event::JobError {
                        job_id,
                        path: None,
                        message: format!(
                            "migration halted: {} free, need {} for the next batch",
                            free,
                            unit_logical + MIGRATE_FREE_MARGIN
                        ),
                    });
                    break;
                }
                let de = compressor.recursive_decompress(
                    unit.paths(),
                    false,
                    &bridge,
                    root.settings.verify,
                );
                summary.files_seen += de.files.load(Ordering::Relaxed);
                summary.bytes_logical += de.total_file_sizes.load(Ordering::Relaxed);
                summary.bytes_before += de.compressed_size_start.load(Ordering::Relaxed);

                // A cancel here leaves this batch decompressed but intact;
                // the next sweep recompresses it with current settings.
                if !control.checkpoint() {
                    cancelled = true;
                    break;
                }
                let co = compressor.recursive_compress(
                    unit.paths(),
                    kind,
                    root.settings.min_ratio,
                    root.settings.zlib_level,
                    &bridge,
                    root.settings.verify,
                );
                summary.bytes_after += co.compressed_size_final.load(Ordering::Relaxed);
                let start = co.compressed_file_count_start.load(Ordering::Relaxed);
                let end = co.compressed_file_count_final.load(Ordering::Relaxed);
                summary.files_compressed += end.saturating_sub(start);
            }
            JobOp::Measure => unreachable!(),
        }

        // 4. Truth the catalog up for this unit.
        match unit {
            WorkUnit::Dir(dir) => scanner::refresh_subtree(catalog, root, dir),
            WorkUnit::Files(paths) => {
                let rels: Vec<String> = paths
                    .iter()
                    .filter_map(|p| shared.rel(p))
                    .collect();
                scanner::refresh_files(catalog, root, rels.iter().map(String::as_str));
            }
        }

        shared.flush_audit();
        bus.publish(Event::UnitDone {
            job_id,
            progress: JobProgress {
                files_done: shared.files_done.load(Ordering::Relaxed),
                files_total: plan.files_total,
                bytes_done: shared.bytes_done.load(Ordering::Relaxed),
                bytes_total: plan.bytes_total,
            },
        });
    }

    // The library releases per-file Task handles *after* it reports final
    // stats (upstream note: progress drop is not synchronous), so the last
    // file's audit row can trail the loop by a few milliseconds. Give the
    // stragglers a moment, then flush.
    std::thread::sleep(Duration::from_millis(100));
    shared.flush_audit();
    repair_bridge.shared.flush_audit();
    summary.files_skipped = shared.skipped.load(Ordering::Relaxed);
    summary.error_count = shared.errors.load(Ordering::Relaxed)
        + repair_bridge.shared.errors.load(Ordering::Relaxed);

    let state = if cancelled {
        JobState::Cancelled
    } else {
        JobState::Finished
    };
    let status = match state {
        JobState::Cancelled => "cancelled",
        _ => "finished",
    };
    let _ = catalog.finish_run(run_id, status, &summary);
    let _ = catalog.set_last_run_at(root.id, crate::catalog::now_secs());
    if let Ok(stats) = catalog.root_stats(root.id) {
        let _ = catalog.insert_snapshot(root.id, stats.logical_bytes, stats.physical_bytes);
    }

    bus.publish(Event::JobFinished {
        job_id,
        state,
        summary,
    });
    (state, summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use cider_ipc::RootSettings;
    use std::fs;
    use std::time::Duration;

    fn wait_for_state(control: &JobControl, want: JobState) {
        for _ in 0..100 {
            if control.job_state() == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("control never reached {want:?}");
    }

    #[test]
    fn control_pause_resume_cancel() {
        let control = Arc::new(JobControl::default());
        assert!(control.checkpoint());

        control.pause();
        assert_eq!(control.job_state(), JobState::Paused);
        let waiter = Arc::clone(&control);
        let handle = std::thread::spawn(move || waiter.checkpoint());
        std::thread::sleep(Duration::from_millis(30));
        assert!(!handle.is_finished(), "checkpoint must block while paused");
        control.resume();
        assert!(handle.join().unwrap());
        wait_for_state(&control, JobState::Running);

        control.cancel();
        assert!(!control.checkpoint());
        assert!(control.is_cancelled());
    }

    /// End-to-end on real APFS: compress a small tree through the unmodified
    /// library, then decompress it back, verifying catalog + summary.
    #[test]
    fn compress_and_decompress_round_trip() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let content = vec![b'a'; 64 * 1024];
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/one.txt"), &content).unwrap();
        fs::write(dir.path().join("two.txt"), &content).unwrap();

        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let settings = RootSettings {
            quiet_window_secs: 0, // files were written just now
            ..Default::default()
        };
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "t", &settings)
            .unwrap();

        let bus = Bus::new();
        let events = bus.subscribe();
        let control = Arc::new(JobControl::default());

        let (state, summary) = execute(
            &catalog,
            &bus,
            1,
            JobOp::Compress,
            JobTrigger::Manual,
            &root,
            None,
            &control,
        );
        assert_eq!(state, JobState::Finished);
        assert_eq!(summary.files_compressed, 2, "summary: {summary:?}");
        assert_eq!(summary.error_count, 0);

        // Files really are UF_COMPRESSED on disk, contents intact.
        for rel in ["sub/one.txt", "two.txt"] {
            let meta = dir.path().join(rel).symlink_metadata().unwrap();
            assert_ne!(meta.st_flags() & libc::UF_COMPRESSED, 0, "{rel} compressed");
            assert_eq!(fs::read(dir.path().join(rel)).unwrap(), content);
        }

        // Catalog reflects it.
        let stats = catalog.root_stats(root.id).unwrap();
        assert_eq!(stats.compressed_files, 2);
        assert_eq!(stats.ready_files, 0);

        // Events include a finish.
        let mut saw_finish = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, Event::JobFinished { .. }) {
                saw_finish = true;
            }
        }
        assert!(saw_finish);

        // Audit trail (incident P2): each replacement recorded the inode
        // swap, algorithm, and policy version.
        let audit = catalog.list_audit(None, Some("replaced"), 10).unwrap();
        assert_eq!(audit.len(), 2, "one row per compressed file: {audit:?}");
        for record in &audit {
            assert_ne!(record.old_inode, record.new_inode);
            assert!(record.old_inode.is_some() && record.new_inode.is_some());
            assert_eq!(record.algorithm.as_deref(), Some("lzfse"));
            assert_eq!(record.policy_version, crate::protected::POLICY_VERSION);
            // The new inode is what's on disk right now.
            let rel = record.path.strip_prefix(&format!("{}/", root.path)).unwrap();
            let on_disk = dir.path().join(rel).symlink_metadata().unwrap().ino();
            assert_eq!(record.new_inode, Some(on_disk));
        }

        // Decompress back.
        let (state, summary) = execute(
            &catalog,
            &bus,
            2,
            JobOp::Decompress,
            JobTrigger::Manual,
            &root,
            None,
            &control,
        );
        assert_eq!(state, JobState::Finished);
        assert_eq!(summary.files_compressed, 2);
        for rel in ["sub/one.txt", "two.txt"] {
            let meta = dir.path().join(rel).symlink_metadata().unwrap();
            assert_eq!(meta.st_flags() & libc::UF_COMPRESSED, 0, "{rel} decompressed");
            assert_eq!(fs::read(dir.path().join(rel)).unwrap(), content);
        }
    }

    /// Migration: LZFSE-compressed files re-compressed as ZLIB, staying
    /// compressed and byte-identical throughout.
    #[test]
    fn migrate_changes_algorithm() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let content = vec![b'm'; 64 * 1024];
        fs::write(dir.path().join("doc.txt"), &content).unwrap();

        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let settings = RootSettings {
            quiet_window_secs: 0,
            ..Default::default()
        };
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "m", &settings)
            .unwrap();

        let bus = Bus::new();
        let control = Arc::new(JobControl::default());
        let (state, _) = execute(
            &catalog,
            &bus,
            1,
            JobOp::Compress,
            JobTrigger::Manual,
            &root,
            None,
            &control,
        );
        assert_eq!(state, JobState::Finished);
        let info = applesauce::info::get(&dir.path().join("doc.txt")).unwrap();
        assert!(info.is_compressed);
        let before_type = format!("{}", info.decmpfs_info.unwrap().unwrap().compression_type);
        assert!(before_type.to_lowercase().contains("lzfse"), "{before_type}");

        // Flip the algorithm and migrate.
        let mut new_settings = settings;
        new_settings.algorithm = Algorithm::Zlib;
        catalog
            .update_root(root.id, Some(&new_settings), None)
            .unwrap();
        let root = catalog.get_root(root.id).unwrap().unwrap();
        let (state, summary) = execute(
            &catalog,
            &bus,
            2,
            JobOp::Migrate,
            JobTrigger::Manual,
            &root,
            None,
            &control,
        );
        assert_eq!(state, JobState::Finished);
        assert_eq!(summary.files_compressed, 1, "{summary:?}");

        let info = applesauce::info::get(&dir.path().join("doc.txt")).unwrap();
        assert!(info.is_compressed, "still compressed after migration");
        let after_type = format!("{}", info.decmpfs_info.unwrap().unwrap().compression_type);
        assert!(after_type.to_lowercase().contains("zlib"), "{after_type}");
        assert_eq!(fs::read(dir.path().join("doc.txt")).unwrap(), content);
    }

    /// Incident regression: stale Ready catalog rows pointing into protected
    /// paths are dropped at the executor's final gate, with a skip record.
    #[test]
    fn sanitize_unit_drops_protected_paths() {
        let protected = ProtectedPaths::from_home(Path::new("/root"));
        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let bus = Bus::new();
        let events = bus.subscribe();
        let shared = Arc::new(BridgeShared {
            job_id: 9,
            run_id: 0,
            root_id: 1,
            root_path: PathBuf::from("/root"),
            catalog,
            bus,
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            audit: Mutex::new(Vec::new()),
            audit_algorithm: Some("lzfse".into()),
            open_files: RwLock::new(None),
        });

        // Mixed file batch: the Chrome path is dropped, the rest proceeds.
        let chrome = PathBuf::from(
            "/root/Library/Application Support/Google/Chrome/Default/History",
        );
        let ok = PathBuf::from("/root/Documents/fine.txt");
        let unit = WorkUnit::Files(vec![chrome.clone(), ok.clone()]);
        let sanitized = sanitize_unit(unit, &protected, &SymlinkTargets::default(), &shared).expect("kept paths remain");
        assert_eq!(sanitized, WorkUnit::Files(vec![ok]));
        assert_eq!(shared.skipped.load(Ordering::Relaxed), 1);
        // The drop left an audit row with the protected-skip reason.
        {
            let audit = shared.audit.lock().unwrap();
            assert_eq!(audit.len(), 1);
            assert_eq!(audit[0].action, "skipped");
            assert!(audit[0].reason.as_deref().unwrap().contains("protected"));
        }
        assert!(events.try_iter().any(|e| matches!(
            e,
            Event::FileSkipped { reason, .. } if reason.contains("protected")
        )));

        // A directory unit containing a protected path is refused whole.
        let unit = WorkUnit::Dir(PathBuf::from("/root/Library"));
        assert!(sanitize_unit(unit, &protected, &SymlinkTargets::default(), &shared).is_none());

        // Fully protected file batch → nothing to do.
        let unit = WorkUnit::Files(vec![chrome]);
        assert!(sanitize_unit(unit, &protected, &SymlinkTargets::default(), &shared).is_none());

        // Untouched units pass through unchanged.
        let unit = WorkUnit::Dir(PathBuf::from("/root/Documents"));
        assert_eq!(sanitize_unit(unit.clone(), &protected, &SymlinkTargets::default(), &shared), Some(unit));
    }

    #[test]
    fn sanitize_unit_reuses_paths_and_reports_each_exclusion_once() {
        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let root = catalog
            .add_root("/root", "r", &RootSettings::default())
            .unwrap();
        let shared = Arc::new(BridgeShared::new(9, 0, &root, &catalog, &Bus::new(), None));
        let protected = ProtectedPaths::from_home(Path::new("/root"));
        let target = PathBuf::from("/root/Setapp/Tool");
        let chrome = PathBuf::from("/root/Library/Application Support/Google/Chrome/History");
        let targets = SymlinkTargets::from([target.clone(), chrome.clone()]);
        let first = PathBuf::from("/root/first");
        let last = PathBuf::from("/root/last");
        let paths = vec![target, first.clone(), chrome, last.clone()];
        let buffer = paths.as_ptr();
        let first_name = paths[1].as_os_str().as_encoded_bytes().as_ptr();
        let unit = sanitize_unit(WorkUnit::Files(paths), &protected, &targets, &shared);
        let Some(WorkUnit::Files(kept)) = unit else {
            panic!("expected both ordinary files");
        };
        assert_eq!(kept, [first, last]);
        assert_eq!(kept.as_ptr(), buffer);
        assert_eq!(kept[0].as_os_str().as_encoded_bytes().as_ptr(), first_name);
        let audit = shared.audit.lock().unwrap();
        assert_eq!(audit.len(), 2);
        assert_eq!(audit[0].reason.as_deref(), Some(PROTECTED_REASON));
        assert_eq!(audit[1].reason.as_deref(), Some(SYMLINK_TARGET_REASON));
    }

    #[test]
    fn sanitize_unit_drops_setapp_symlink_targets() {
        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let root = catalog
            .add_root("/root", "r", &RootSettings::default())
            .unwrap();
        let shared = Arc::new(BridgeShared::new(9, 0, &root, &catalog, &Bus::new(), None));
        let protected = ProtectedPaths::from_home(Path::new("/nonexistent-home"));
        let target =
            PathBuf::from("/root/Setapp/Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo");
        let targets = SymlinkTargets::from([target.clone()]);

        let tool = PathBuf::from("/root/Setapp/Tool.app/Contents/MacOS/Tool");
        let unit = WorkUnit::Files(vec![target, tool.clone()]);
        assert_eq!(
            sanitize_unit(unit, &protected, &targets, &shared),
            Some(WorkUnit::Files(vec![tool]))
        );
        // The library's walker must never be handed a directory holding one.
        let unit = WorkUnit::Dir(PathBuf::from("/root/Setapp"));
        assert!(sanitize_unit(unit, &protected, &targets, &shared).is_none());
        let unit = WorkUnit::Dir(PathBuf::from("/root/Other.app"));
        assert_eq!(
            sanitize_unit(unit.clone(), &protected, &targets, &shared),
            Some(unit)
        );

        assert_eq!(shared.skipped.load(Ordering::Relaxed), 2);
        let audit = shared.audit.lock().unwrap();
        assert!(audit
            .iter()
            .all(|row| row.reason.as_deref() == Some(SYMLINK_TARGET_REASON)));
    }

    /// Incident 2026-09-25, as found on disk: SetappAgent stripped the flag
    /// from a compressed framework binary through its symlink. Repair brings
    /// the bytes back and leaves the binary uncompressed, so the agent's next
    /// pass has nothing to strip; an orphan that isn't a symlink target is
    /// simply restored.
    #[test]
    fn repair_restores_orphans_and_decompresses_setapp_targets() {
        let (_dir, setapp) = crate::setapp::tests::setapp_fixture();
        let framework_binary =
            setapp.join("Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo");
        let tool = setapp.join("Tool.app/Contents/MacOS/Tool");
        let framework_bytes = fs::read(&framework_binary).unwrap();
        let tool_bytes = fs::read(&tool).unwrap();
        for path in [&framework_binary, &tool] {
            orphans::tests::compress(path);
            orphans::tests::strip_compressed_flag(path);
        }

        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let root = catalog
            .add_root(setapp.to_str().unwrap(), "setapp", &RootSettings::default())
            .unwrap();
        let rules = Arc::new(crate::rules::EffectiveRules::empty());
        scanner::scan_root(&catalog, &Bus::new(), &root, &rules).unwrap();
        let orphaned = catalog
            .files_with_reason(root.id, EntryState::Error, ORPHANED_REASON)
            .unwrap();
        assert_eq!(orphaned.len(), 2, "{orphaned:?}");

        let targets = SetappFolders::at(vec![setapp.clone()]).symlink_targets(&setapp);
        let bridge = EventBridge {
            shared: Arc::new(BridgeShared::new(1, 0, &root, &catalog, &Bus::new(), None)),
        };
        repair(
            &mut applesauce::FileCompressor::new(),
            &bridge,
            true,
            &orphaned,
            &targets,
        );

        assert!(!is_compressed(&framework_binary));
        assert_eq!(fs::read(&framework_binary).unwrap(), framework_bytes);
        assert!(is_compressed(&tool));
        assert_eq!(fs::read(&tool).unwrap(), tool_bytes);
        assert_eq!(bridge.shared.errors.load(Ordering::Relaxed), 0);

        assert_eq!(
            catalog
                .files_with_reason(root.id, EntryState::Wont, SYMLINK_TARGET_REASON)
                .unwrap(),
            ["Tool.app/Contents/Frameworks/Foo.framework/Versions/A/Foo"]
        );
        let compressed = catalog
            .candidate_files(root.id, EntryState::Compressed)
            .unwrap();
        assert_eq!(compressed.len(), 1);
        assert_eq!(compressed[0].rel_path, "Tool.app/Contents/MacOS/Tool");
    }

    /// Nightly sweeps used to re-read every incompressible file: each scan
    /// overwrote the library's verdict with "ready".
    #[test]
    fn second_sweep_skips_known_incompressible_files() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .take(64 * 1024)
        .collect();
        fs::create_dir(dir.path().join("sub")).unwrap();
        for name in ["sub/one.bin", "sub/two.bin", "top.bin"] {
            fs::write(dir.path().join(name), &noise).unwrap();
        }

        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let settings = RootSettings {
            quiet_window_secs: 0,
            ..Default::default()
        };
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "n", &settings)
            .unwrap();
        let sweep = |job_id| {
            let bus = Bus::new();
            let events = bus.subscribe();
            let control = Arc::new(JobControl::default());
            let (state, _) = execute(
                &catalog,
                &bus,
                job_id,
                JobOp::Compress,
                JobTrigger::Schedule,
                &root,
                None,
                &control,
            );
            assert_eq!(state, JobState::Finished);
            events
                .try_iter()
                .filter(|e| matches!(e, Event::FileStarted { .. }))
                .count()
        };

        assert_eq!(sweep(1), 3);
        assert_eq!(catalog.root_stats(root.id).unwrap().wont_files, 3);
        assert_eq!(sweep(2), 0);

        // One new file next to them must not drag them back in.
        fs::write(dir.path().join("sub/new.txt"), vec![b'a'; 64 * 1024]).unwrap();
        assert_eq!(sweep(3), 1);
        assert_eq!(catalog.root_stats(root.id).unwrap().wont_files, 3);
    }

    #[test]
    fn cancelled_before_start_does_nothing() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        fs::write(dir.path().join("a.txt"), vec![b'a'; 32 * 1024]).unwrap();

        let catalog = Arc::new(Catalog::open_in_memory().unwrap());
        let settings = RootSettings {
            quiet_window_secs: 0,
            ..Default::default()
        };
        let root = catalog
            .add_root(dir.path().to_str().unwrap(), "t", &settings)
            .unwrap();

        let control = Arc::new(JobControl::default());
        control.cancel();
        let (state, _) = execute(
            &catalog,
            &Bus::new(),
            1,
            JobOp::Compress,
            JobTrigger::Manual,
            &root,
            None,
            &control,
        );
        assert_eq!(state, JobState::Cancelled);
        let meta = dir.path().join("a.txt").symlink_metadata().unwrap();
        assert_eq!(meta.st_flags() & libc::UF_COMPRESSED, 0);
    }
}
