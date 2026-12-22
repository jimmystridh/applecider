//! cider-engine: everything between the IPC boundary and the unmodified
//! applesauce crates — catalog, rules, scanning, planning, execution,
//! scheduling, and volume measurement (design §3–§6).

pub mod catalog;
pub mod events;
pub mod executor;
pub mod orphans;
pub mod planner;
pub mod protected;
pub mod rules;
pub mod scanner;
pub mod scheduler;
pub mod setapp;
pub mod sysinfo;
pub mod volume;
pub mod watcher;

use catalog::Catalog;
use cider_ipc::{
    Algorithm, CatalogQueryParams, CatalogQueryResult, Event, Hello, JobInfo, JobOp, JobState, JobTrigger,
    Root, RootSettings, Rule, SystemStatus, VolumeStatus,
};
use events::Bus;
use executor::JobControl;
use rules::EffectiveRules;
use scheduler::Gates;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug)]
pub enum EngineError {
    Invalid(String),
    Io(std::io::Error),
    Db(rusqlite::Error),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Invalid(msg) => write!(f, "{msg}"),
            EngineError::Io(e) => write!(f, "io error: {e}"),
            EngineError::Db(e) => write!(f, "catalog error: {e}"),
        }
    }
}

impl std::error::Error for EngineError {}

impl From<std::io::Error> for EngineError {
    fn from(e: std::io::Error) -> Self {
        EngineError::Io(e)
    }
}

impl From<rusqlite::Error> for EngineError {
    fn from(e: rusqlite::Error) -> Self {
        EngineError::Db(e)
    }
}

pub type EngineResult<T> = Result<T, EngineError>;

/// Paths that can never become managed locations (design §9).
const DENY_PREFIXES: &[&str] = &[
    "/System", "/Library", "/private", "/dev", "/bin", "/sbin", "/usr", "/cores",
];

/// Audit retention: 90 days is plenty to diagnose an incident.
const AUDIT_RETENTION_SECS: i64 = 90 * 24 * 3600;
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// Catalog upkeep that is too slow for the startup path: clients can connect
/// while it runs.
fn spawn_maintenance(catalog: &Arc<Catalog>) {
    let catalog = Arc::downgrade(catalog);
    std::thread::Builder::new()
        .name("cider-maintenance".into())
        .spawn(move || {
            while let Some(catalog) = catalog.upgrade() {
                if let Err(e) = catalog.upgrade_indexes() {
                    tracing::warn!("catalog index upgrade failed: {e}");
                }
                match catalog.prune_audit(AUDIT_RETENTION_SECS) {
                    Ok(0) => {}
                    Ok(pruned) => tracing::info!("dropped {pruned} expired audit rows"),
                    Err(e) => tracing::warn!("audit pruning failed: {e}"),
                }
                drop(catalog);
                std::thread::sleep(MAINTENANCE_INTERVAL);
            }
        })
        .expect("spawn maintenance thread");
}

/// Whether files judged incompressible under `old` deserve another try.
fn compression_changed(old: &RootSettings, new: &RootSettings) -> bool {
    old.algorithm != new.algorithm
        || old.min_ratio != new.min_ratio
        || (new.algorithm == Algorithm::Zlib && old.zlib_level != new.zlib_level)
}

struct JobRecord {
    info: JobInfo,
    control: Arc<JobControl>,
    root: Option<Root>,
    mount_point: Option<String>,
}

pub struct Engine {
    catalog: Arc<Catalog>,
    bus: Bus,
    jobs: Mutex<Vec<JobRecord>>,
    job_tx: crossbeam_channel::Sender<u64>,
    next_job_id: AtomicU64,
    /// Roots with a scan in flight, and whether another was requested since it
    /// started; shared with scan threads by Arc.
    scanning: Arc<Mutex<HashMap<i64, bool>>>,
    /// FSEvents change tracker (agent only; None until `enable_watching`).
    watcher: Mutex<Option<Arc<watcher::RootWatcher>>>,
}

impl Engine {
    /// Open (or create) the catalog and start the single job-worker thread.
    pub fn start(catalog_path: &Path) -> EngineResult<Arc<Self>> {
        Self::start_with_catalog(Catalog::open(catalog_path)?)
    }

    /// In-memory catalog, for tests.
    pub fn start_in_memory() -> EngineResult<Arc<Self>> {
        Self::start_with_catalog(Catalog::open_in_memory()?)
    }

    fn start_with_catalog(catalog: Catalog) -> EngineResult<Arc<Self>> {
        if let Ok(orphaned) = catalog.mark_orphaned_runs() {
            if orphaned > 0 {
                tracing::info!("closed {orphaned} run(s) interrupted by a previous shutdown");
            }
        }
        // Safety-policy catch-up: rows scanned under an older policy may
        // still be Ready inside now-protected paths; neutralize them before
        // any job can plan from them.
        if let Some(protected) = protected::ProtectedPaths::current() {
            if let Ok(roots) = catalog.list_roots() {
                for root in &roots {
                    let root_path = Path::new(&root.path);
                    for protected_path in protected.within(root_path) {
                        if let Ok(rel) = protected_path.strip_prefix(root_path) {
                            let rel = rel.to_string_lossy();
                            if let Ok(n) = catalog.mark_prefix_excluded(
                                root.id,
                                &rel,
                                protected::PROTECTED_REASON,
                            ) {
                                if n > 0 {
                                    tracing::info!(
                                        "excluded {n} stale catalog rows under {} (root {})",
                                        protected_path.display(),
                                        root.id
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        let (job_tx, job_rx) = crossbeam_channel::unbounded();
        let catalog = Arc::new(catalog);
        spawn_maintenance(&catalog);
        let engine = Arc::new(Engine {
            catalog,
            bus: Bus::new(),
            jobs: Mutex::new(Vec::new()),
            job_tx,
            next_job_id: AtomicU64::new(1),
            scanning: Arc::new(Mutex::new(HashMap::new())),
            watcher: Mutex::new(None),
        });
        let worker = Arc::clone(&engine);
        std::thread::Builder::new()
            .name("cider-jobs".into())
            .spawn(move || worker.worker_loop(job_rx))
            .expect("spawn worker thread");
        Ok(engine)
    }

    pub fn subscribe(&self) -> crossbeam_channel::Receiver<Event> {
        self.bus.subscribe()
    }

    /// Start FSEvents watching for all roots (design §4 tier 2). Called by
    /// the agent; sweeps then rescan only changed subtrees, and Continuous
    /// schedules become active.
    pub fn enable_watching(&self) -> EngineResult<()> {
        let root_watcher = watcher::RootWatcher::new()
            .map_err(|e| EngineError::Invalid(format!("cannot start file watcher: {e}")))?;
        let root_watcher = Arc::new(root_watcher);
        for root in self.catalog.list_roots()? {
            root_watcher.watch_root(root.id, Path::new(&root.path));
        }
        *self.watcher.lock().unwrap() = Some(root_watcher);
        Ok(())
    }

    fn current_watcher(&self) -> Option<Arc<watcher::RootWatcher>> {
        self.watcher.lock().unwrap().clone()
    }

    pub fn hello(&self) -> Hello {
        Hello {
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: cider_ipc::PROTOCOL_VERSION,
        }
    }

    // -- roots ---------------------------------------------------------------

    pub fn roots_list(&self) -> EngineResult<Vec<Root>> {
        Ok(self.catalog.list_roots()?)
    }

    pub fn root_add(&self, path: &str, settings: Option<RootSettings>) -> EngineResult<Root> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| EngineError::Invalid(format!("cannot resolve {path}: {e}")))?;
        let canonical_str = canonical.to_string_lossy().into_owned();

        if canonical == Path::new("/") {
            return Err(EngineError::Invalid(
                "the volume root cannot be a managed location — use volume measurement instead"
                    .into(),
            ));
        }
        for deny in DENY_PREFIXES {
            if canonical.starts_with(deny) {
                return Err(EngineError::Invalid(format!(
                    "{canonical_str} is inside {deny}, which cannot be managed"
                )));
            }
        }
        if canonical.starts_with(cider_ipc::support_dir()) {
            return Err(EngineError::Invalid(
                "the agent's own data directory cannot be managed".into(),
            ));
        }
        // Hard safety boundary: never allow a protected path (or anything
        // inside one) to become a root. Fails closed if HOME is unknowable.
        let protected = protected::ProtectedPaths::current().ok_or_else(|| {
            EngineError::Invalid("cannot determine the home directory; refusing to add".into())
        })?;
        if protected.is_protected(&canonical) {
            return Err(EngineError::Invalid(format!(
                "{canonical_str} contains live application data (databases held open by \
                 running apps); compressing it can corrupt them"
            )));
        }
        if let Some(home) = std::env::var_os("HOME") {
            if rules::inside_cloud_sync_root(Path::new(&home), &canonical) {
                return Err(EngineError::Invalid(format!(
                    "{canonical_str} is inside a cloud-synced location (iCloud Drive / File \
                     Provider); compressing it would fight the sync engine"
                )));
            }
        }
        let volume = sysinfo::volume_info(&canonical)?;
        if !volume.supports_compression() {
            return Err(EngineError::Invalid(format!(
                "volume {} ({}) does not support transparent compression",
                volume.mount_point, volume.fs_type
            )));
        }

        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| canonical_str.clone());
        let root = self
            .catalog
            .add_root(&canonical_str, &name, &settings.unwrap_or_default())
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(err, _)
                    if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    EngineError::Invalid(format!("{canonical_str} is already managed"))
                }
                other => EngineError::Db(other),
            })?;
        if let Some(watcher) = self.current_watcher() {
            watcher.watch_root(root.id, &canonical);
        }
        self.spawn_rescan(root.clone());
        Ok(root)
    }

    pub fn root_update(
        &self,
        root_id: i64,
        settings: Option<RootSettings>,
        paused: Option<bool>,
    ) -> EngineResult<Root> {
        let previous = self.catalog.get_root(root_id)?;
        self.catalog
            .update_root(root_id, settings.as_ref(), paused)?;
        if let (Some(previous), Some(settings)) = (previous, settings) {
            if compression_changed(&previous.settings, &settings) {
                self.catalog.retry_incompressible(root_id)?;
            }
        }
        self.catalog
            .get_root(root_id)?
            .ok_or_else(|| EngineError::Invalid(format!("no root {root_id}")))
    }

    pub fn root_remove(&self, root_id: i64) -> EngineResult<()> {
        if let Some(watcher) = self.current_watcher() {
            watcher.unwatch_root(root_id);
        }
        Ok(self.catalog.remove_root(root_id)?)
    }

    pub fn rules_set(&self, root_id: i64, rules: &[Rule]) -> EngineResult<()> {
        EffectiveRules::new(rules)
            .map_err(|e| EngineError::Invalid(format!("invalid glob pattern: {e}")))?;
        if self.catalog.get_rules(root_id)? == rules {
            return Ok(()); // saving other settings must not cost a full rescan
        }
        self.catalog.set_rules(root_id, rules)?;
        if let Some(root) = self.catalog.get_root(root_id)? {
            self.spawn_rescan(root);
        }
        Ok(())
    }

    // -- catalog ---------------------------------------------------------------

    pub fn catalog_query(&self, params: &CatalogQueryParams) -> EngineResult<CatalogQueryResult> {
        let (entries, next_cursor) = self.catalog.query_entries(params)?;
        let stats = self.catalog.root_stats(params.root_id)?;
        Ok(CatalogQueryResult {
            entries,
            next_cursor,
            stats,
        })
    }

    pub fn rescan(&self, root_id: i64) -> EngineResult<()> {
        let root = self
            .catalog
            .get_root(root_id)?
            .ok_or_else(|| EngineError::Invalid(format!("no root {root_id}")))?;
        self.spawn_rescan(root);
        Ok(())
    }

    fn spawn_rescan(&self, root: Root) {
        // One concurrent scan per root. A request made during a scan runs
        // after it: the scan may have started with outdated rules.
        {
            let mut scanning = self.scanning.lock().unwrap();
            if let Some(requested_again) = scanning.get_mut(&root.id) {
                *requested_again = true;
                return;
            }
            scanning.insert(root.id, false);
        }
        let catalog = Arc::clone(&self.catalog);
        let bus = self.bus.clone();
        let scanning = Arc::clone(&self.scanning);
        let watcher = self.current_watcher();
        std::thread::spawn(move || loop {
            let stored = catalog.get_rules(root.id).unwrap_or_default();
            let rules = rules::effective_for(Path::new(&root.path), &stored);
            match scanner::scan_root(&catalog, &bus, &root, &Arc::new(rules)) {
                Ok(_) => {
                    if let Some(watcher) = &watcher {
                        watcher.mark_baseline(root.id);
                    }
                }
                Err(e) => tracing::warn!("scan of {} failed: {e}", root.path),
            }
            let mut scanning = scanning.lock().unwrap();
            match scanning.get_mut(&root.id) {
                Some(requested_again) if *requested_again => *requested_again = false,
                _ => {
                    scanning.remove(&root.id);
                    return;
                }
            }
        });
    }

    // -- jobs ---------------------------------------------------------------

    pub fn job_start(
        &self,
        op: JobOp,
        root_id: Option<i64>,
        mount_point: Option<String>,
        trigger: JobTrigger,
    ) -> EngineResult<JobInfo> {
        let (root, mount) = match op {
            JobOp::Compress | JobOp::Decompress | JobOp::Migrate => {
                let id = root_id
                    .ok_or_else(|| EngineError::Invalid("root_id required for this op".into()))?;
                let root = self
                    .catalog
                    .get_root(id)?
                    .ok_or_else(|| EngineError::Invalid(format!("no root {id}")))?;
                (Some(root), None)
            }
            JobOp::Measure => {
                let mount = mount_point
                    .ok_or_else(|| EngineError::Invalid("mount_point required for measure".into()))?;
                (None, Some(mount))
            }
        };

        let info = JobInfo {
            id: self.next_job_id.fetch_add(1, Ordering::Relaxed),
            root_id: root.as_ref().map(|r| r.id),
            op,
            trigger,
            state: JobState::Queued,
        };
        let record = JobRecord {
            info: info.clone(),
            control: Arc::new(JobControl::default()),
            root,
            mount_point: mount,
        };
        self.jobs.lock().unwrap().push(record);
        self.bus.publish(Event::JobQueued { job: info.clone() });
        let _ = self.job_tx.send(info.id);
        Ok(info)
    }

    pub fn jobs_list(&self) -> Vec<JobInfo> {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter().map(|r| r.info.clone()).collect()
    }

    pub fn job_pause(&self, job_id: u64) -> EngineResult<()> {
        self.with_job(job_id, |record| {
            record.control.pause();
            record.info.state = JobState::Paused;
        })
    }

    pub fn job_resume(&self, job_id: u64) -> EngineResult<()> {
        self.with_job(job_id, |record| {
            record.control.resume();
            if record.info.state == JobState::Paused {
                record.info.state = JobState::Running;
            }
        })
    }

    pub fn job_cancel(&self, job_id: u64) -> EngineResult<()> {
        self.with_job(job_id, |record| {
            record.control.cancel();
        })
    }

    fn with_job(&self, job_id: u64, f: impl FnOnce(&mut JobRecord)) -> EngineResult<()> {
        let mut jobs = self.jobs.lock().unwrap();
        let record = jobs
            .iter_mut()
            .find(|r| r.info.id == job_id)
            .ok_or_else(|| EngineError::Invalid(format!("no job {job_id}")))?;
        f(record);
        let state = record.info.state;
        let id = record.info.id;
        drop(jobs);
        self.bus.publish(Event::JobStateChanged { job_id: id, state });
        Ok(())
    }

    pub fn has_active_job_for(&self, root_id: i64) -> bool {
        let jobs = self.jobs.lock().unwrap();
        jobs.iter().any(|r| {
            r.info.root_id == Some(root_id)
                && matches!(
                    r.info.state,
                    JobState::Queued | JobState::Running | JobState::Paused
                )
        })
    }

    fn set_job_state(&self, job_id: u64, state: JobState) {
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(record) = jobs.iter_mut().find(|r| r.info.id == job_id) {
            record.info.state = state;
        }
        drop(jobs);
        self.bus.publish(Event::JobStateChanged { job_id, state });
    }

    fn worker_loop(self: Arc<Self>, rx: crossbeam_channel::Receiver<u64>) {
        for job_id in rx {
            let (control, root, mount, op, trigger) = {
                let jobs = self.jobs.lock().unwrap();
                let Some(record) = jobs.iter().find(|r| r.info.id == job_id) else {
                    continue;
                };
                (
                    Arc::clone(&record.control),
                    record.root.clone(),
                    record.mount_point.clone(),
                    record.info.op,
                    record.info.trigger,
                )
            };

            if control.is_cancelled() {
                self.set_job_state(job_id, JobState::Cancelled);
                self.bus.publish(Event::JobFinished {
                    job_id,
                    state: JobState::Cancelled,
                    summary: Default::default(),
                });
                continue;
            }

            self.set_job_state(job_id, JobState::Running);
            let final_state = match op {
                JobOp::Compress | JobOp::Decompress | JobOp::Migrate => {
                    let root = root.expect("root-scoped jobs carry a root");
                    // Compress sweeps use incremental scanning once a watched
                    // baseline exists; decompress/migrate always re-verify the
                    // full catalog.
                    let watcher = self.current_watcher();
                    let scan_scope = if op == JobOp::Compress {
                        watcher.as_ref().and_then(|w| w.take_dirty(root.id))
                    } else {
                        None
                    };
                    let was_full_scan = scan_scope.is_none();
                    let (state, _summary) = executor::execute(
                        &self.catalog,
                        &self.bus,
                        job_id,
                        op,
                        trigger,
                        &root,
                        scan_scope,
                        &control,
                    );
                    if was_full_scan && state == JobState::Finished {
                        if let Some(watcher) = watcher {
                            watcher.mark_baseline(root.id);
                        }
                    }
                    state
                }
                JobOp::Measure => {
                    let mount = mount.expect("measure jobs carry a mount point");
                    let result =
                        volume::measure(&self.catalog, &self.bus, &control, job_id, &mount);
                    let state = volume::measure_terminal_state(&result);
                    if let Err(e) = result {
                        self.bus.publish(Event::JobError {
                            job_id,
                            path: None,
                            message: format!("measurement failed: {e}"),
                        });
                    }
                    self.bus.publish(Event::JobFinished {
                        job_id,
                        state,
                        summary: Default::default(),
                    });
                    state
                }
            };
            self.set_job_state(job_id, final_state);
        }
    }

    // -- history ----------------------------------------------------------------

    pub fn history_runs(&self, root_id: Option<i64>, limit: u32) -> EngineResult<Vec<cider_ipc::RunRecord>> {
        Ok(self.catalog.list_runs(root_id, limit.min(1000))?)
    }

    pub fn history_snapshots(
        &self,
        root_id: Option<i64>,
        limit: u32,
    ) -> EngineResult<Vec<cider_ipc::SnapshotRecord>> {
        Ok(self.catalog.list_snapshots(root_id, limit.min(5000))?)
    }

    pub fn history_errors(&self, run_id: i64) -> EngineResult<Vec<cider_ipc::RunErrorRecord>> {
        Ok(self.catalog.list_run_errors(run_id, 1000)?)
    }

    pub fn rules_list(&self, root_id: i64) -> EngineResult<Vec<Rule>> {
        Ok(self.catalog.get_rules(root_id)?)
    }

    pub fn audit_list(
        &self,
        run_id: Option<i64>,
        action: Option<&str>,
        limit: u32,
    ) -> EngineResult<Vec<cider_ipc::AuditRecord>> {
        Ok(self.catalog.list_audit(run_id, action, limit.min(5000))?)
    }

    // -- volumes & status -----------------------------------------------------

    pub fn volumes_list(&self) -> Vec<VolumeStatus> {
        sysinfo::list_volumes()
            .into_iter()
            .map(|v| {
                let latest_snapshot = self
                    .catalog
                    .latest_volume_snapshot(&v.mount_point)
                    .ok()
                    .flatten();
                let name = if v.mount_point == "/" {
                    "Macintosh HD".to_owned()
                } else {
                    Path::new(&v.mount_point)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| v.mount_point.clone())
                };
                VolumeStatus {
                    name,
                    supports_compression: v.supports_compression(),
                    mount_point: v.mount_point,
                    fs_type: v.fs_type,
                    capacity_bytes: v.capacity_bytes,
                    free_bytes: v.free_bytes,
                    latest_snapshot,
                }
            })
            .collect()
    }

    pub fn system_status(&self) -> SystemStatus {
        SystemStatus {
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: cider_ipc::PROTOCOL_VERSION,
            on_ac_power: sysinfo::on_ac_power(),
            jobs: self.jobs_list(),
        }
    }

    // -- scheduler ------------------------------------------------------------

    /// Spawn the recurring-sweep loop (design §6). Returns immediately.
    pub fn start_scheduler(self: &Arc<Self>, gates: Arc<dyn Gates>, tick: Duration) {
        let engine = Arc::clone(self);
        std::thread::Builder::new()
            .name("cider-scheduler".into())
            .spawn(move || {
                let mut deferred_until: HashMap<i64, i64> = HashMap::new();
                loop {
                    std::thread::sleep(tick);
                    engine.scheduler_tick(&*gates, &mut deferred_until);
                }
            })
            .expect("spawn scheduler thread");
    }

    /// After this much quiet following changes, a Continuous root sweeps.
    pub const CONTINUOUS_QUIET: Duration = Duration::from_secs(300);

    /// A Continuous root is due when it has pending changes and they've gone
    /// quiet — or when watching is active but no baseline scan has happened
    /// yet and something changed (bootstrap full sweep).
    fn continuous_due(&self, root: &Root) -> bool {
        if root.settings.schedule != cider_ipc::Schedule::Continuous {
            return false;
        }
        let Some(watcher) = self.current_watcher() else {
            return false; // no watcher (GUI-less test engine): stays manual
        };
        let (dirty, quiet_for) = watcher.dirty_info(root.id);
        dirty > 0 && quiet_for.is_some_and(|d| d >= Self::CONTINUOUS_QUIET)
    }

    /// One evaluation pass; extracted for tests.
    pub fn scheduler_tick(&self, gates: &dyn Gates, deferred_until: &mut HashMap<i64, i64>) {
        let now = catalog::now_secs();
        let Ok(roots) = self.catalog.list_roots() else {
            return;
        };
        for root in roots {
            let due = scheduler::is_due(root.settings.schedule, root.last_run_at, now)
                || self.continuous_due(&root);
            if root.paused || !due || self.has_active_job_for(root.id) {
                continue;
            }
            if deferred_until.get(&root.id).copied().unwrap_or(0) > now {
                continue;
            }
            if !gates.all_pass(Path::new(&root.path)) {
                deferred_until.insert(root.id, now + scheduler::DEFER_SECS);
                tracing::info!("sweep of {} deferred: gates failed", root.path);
                continue;
            }
            deferred_until.remove(&root.id);
            let _ = self.job_start(JobOp::Compress, Some(root.id), None, JobTrigger::Schedule);
        }
    }

    pub fn catalog_handle(&self) -> Arc<Catalog> {
        Arc::clone(&self.catalog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_list_rejects_system_paths() {
        let engine = Engine::start_in_memory().unwrap();
        for path in ["/", "/System", "/usr/bin", "/private/tmp"] {
            assert!(
                matches!(engine.root_add(path, None), Err(EngineError::Invalid(_))),
                "{path} must be rejected"
            );
        }
    }

    #[test]
    fn only_compression_settings_reopen_incompressible_files() {
        let old = RootSettings::default();
        let rescheduled = RootSettings {
            schedule: cider_ipc::Schedule::Continuous,
            verify: !old.verify,
            zlib_level: old.zlib_level + 1, // unused by the default LZFSE
            ..old
        };
        assert!(!compression_changed(&old, &rescheduled));
        let zlib = RootSettings {
            algorithm: Algorithm::Zlib,
            ..old
        };
        assert!(compression_changed(&old, &zlib));
        let stronger = RootSettings {
            zlib_level: zlib.zlib_level + 1,
            ..zlib
        };
        assert!(compression_changed(&zlib, &stronger));
        let laxer = RootSettings {
            min_ratio: 0.99,
            ..old
        };
        assert!(compression_changed(&old, &laxer));
    }

    /// Incident regression: protected paths (and their descendants, and
    /// symlinks to them) can never become managed roots. Paths are checked
    /// only when they exist on the machine running the tests.
    #[test]
    fn protected_roots_rejected() {
        let engine = Engine::start_in_memory().unwrap();
        let home = std::env::var("HOME").unwrap();
        let candidates = [
            format!("{home}/Library/Application Support/Google/Chrome"),
            format!("{home}/Library/Application Support/Google/Chrome/Default"),
            format!("{home}/Library/Application Support/AppleCider"),
            format!("{home}/Library/Messages"),
            format!("{home}/Library/Containers"),
        ];
        for path in &candidates {
            if !Path::new(path).exists() {
                continue;
            }
            assert!(
                matches!(engine.root_add(path, None), Err(EngineError::Invalid(_))),
                "{path} must be rejected as a root"
            );
        }

        // A symlink pointing into a protected path is resolved and rejected.
        let chrome = format!("{home}/Library/Application Support/Google/Chrome");
        if Path::new(&chrome).exists() {
            let link_dir = tempfile::Builder::new()
                .prefix(".cider-test-")
                .tempdir_in(&home)
                .unwrap();
            let link = link_dir.path().join("sneaky");
            std::os::unix::fs::symlink(&chrome, &link).unwrap();
            assert!(
                matches!(
                    engine.root_add(link.to_str().unwrap(), None),
                    Err(EngineError::Invalid(_))
                ),
                "symlink into Chrome must be rejected"
            );
        }
    }
}
