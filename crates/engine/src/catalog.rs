//! SQLite catalog per design §4. The catalog is advisory: the applesauce
//! library re-decides per file at execution time, and its verdicts flow back
//! in through the Progress callbacks.

use cider_ipc::{
    AuditRecord, CatalogQueryParams, DirUsage, Entry, EntryState, JobTrigger, Root, RootSettings,
    RootStats, Rule, RunErrorRecord, RunRecord, RunSummary, SnapshotRecord, VolumeSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

pub struct Catalog {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS roots (
    id            INTEGER PRIMARY KEY,
    path          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    settings_json TEXT NOT NULL,
    paused        INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL,
    last_run_at   INTEGER
);
CREATE TABLE IF NOT EXISTS rules (
    id      INTEGER PRIMARY KEY,
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    pattern TEXT NOT NULL,
    match_kind TEXT NOT NULL CHECK (match_kind IN ('path','glob')),
    action  TEXT NOT NULL CHECK (action IN ('include','exclude'))
);
CREATE TABLE IF NOT EXISTS entries (
    root_id      INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    rel_path     TEXT NOT NULL,
    is_dir       INTEGER NOT NULL,
    size         INTEGER NOT NULL,
    mtime_ns     INTEGER NOT NULL,
    on_disk_size INTEGER NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('compressed','ready','wont','excluded','error')),
    reason       TEXT,
    scanned_at   INTEGER NOT NULL,
    PRIMARY KEY (root_id, rel_path)
);
CREATE INDEX IF NOT EXISTS entries_by_state ON entries(root_id, state);
CREATE TABLE IF NOT EXISTS runs (
    id          INTEGER PRIMARY KEY,
    root_id     INTEGER REFERENCES roots(id) ON DELETE CASCADE,
    trigger     TEXT NOT NULL,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER,
    status      TEXT NOT NULL DEFAULT 'running',
    files_seen  INTEGER NOT NULL DEFAULT 0,
    files_compressed INTEGER NOT NULL DEFAULT 0,
    files_skipped    INTEGER NOT NULL DEFAULT 0,
    bytes_logical    INTEGER NOT NULL DEFAULT 0,
    bytes_before     INTEGER NOT NULL DEFAULT 0,
    bytes_after      INTEGER NOT NULL DEFAULT 0,
    error_count      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS run_errors (
    run_id  INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    path    TEXT NOT NULL,
    message TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS snapshots (
    root_id        INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    taken_at       INTEGER NOT NULL,
    logical_bytes  INTEGER NOT NULL,
    physical_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS audit_log (
    id           INTEGER PRIMARY KEY,
    run_id       INTEGER NOT NULL,
    root_id      INTEGER,
    at           INTEGER NOT NULL,
    path         TEXT NOT NULL,
    action       TEXT NOT NULL CHECK (action IN ('replaced','skipped','error')),
    reason       TEXT,
    old_inode    INTEGER,
    new_inode    INTEGER,
    size         INTEGER,
    algorithm    TEXT,
    policy_version INTEGER NOT NULL,
    db_marker    INTEGER NOT NULL DEFAULT 0,
    open_at_preflight INTEGER
);
CREATE INDEX IF NOT EXISTS audit_by_run ON audit_log(run_id);
CREATE TABLE IF NOT EXISTS volume_snapshots (
    mount_point      TEXT NOT NULL,
    taken_at         INTEGER NOT NULL,
    files            INTEGER NOT NULL,
    compressed_files INTEGER NOT NULL,
    logical_bytes    INTEGER NOT NULL,
    physical_bytes   INTEGER NOT NULL,
    free_bytes       INTEGER NOT NULL,
    partial          INTEGER NOT NULL,
    skipped_dirs     INTEGER NOT NULL,
    top_uncompressed_json TEXT NOT NULL
);
";

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

pub fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64
}

fn state_str(state: EntryState) -> &'static str {
    match state {
        EntryState::Compressed => "compressed",
        EntryState::Ready => "ready",
        EntryState::Wont => "wont",
        EntryState::Excluded => "excluded",
        EntryState::Error => "error",
    }
}

fn state_from_str(s: &str) -> EntryState {
    match s {
        "compressed" => EntryState::Compressed,
        "ready" => EntryState::Ready,
        "wont" => EntryState::Wont,
        "excluded" => EntryState::Excluded,
        _ => EntryState::Error,
    }
}

#[derive(Debug, Clone)]
pub struct EntryRow {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub on_disk_size: u64,
    pub state: EntryState,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CandidateFile {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i64,
}

/// One audit-trail entry awaiting insertion (`at` and `policy_version` are
/// stamped at write time).
#[derive(Debug, Clone)]
pub struct AuditRow {
    pub run_id: i64,
    pub root_id: Option<i64>,
    pub path: String,
    /// 'replaced' | 'skipped' | 'error'
    pub action: &'static str,
    pub reason: Option<String>,
    pub old_inode: Option<u64>,
    pub new_inode: Option<u64>,
    pub size: Option<u64>,
    pub algorithm: Option<String>,
    pub db_marker: bool,
    pub open_at_preflight: Option<bool>,
}

impl Catalog {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    // -- roots --------------------------------------------------------------

    pub fn add_root(&self, path: &str, name: &str, settings: &RootSettings) -> Result<Root> {
        let conn = self.conn.lock().unwrap();
        let settings_json = serde_json::to_string(settings).unwrap();
        let created_at = now_secs();
        conn.execute(
            "INSERT INTO roots (path, name, settings_json, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![path, name, settings_json, created_at],
        )?;
        let id = conn.last_insert_rowid();
        Ok(Root {
            id,
            path: path.to_owned(),
            name: name.to_owned(),
            settings: *settings,
            paused: false,
            created_at,
            last_run_at: None,
        })
    }

    pub fn list_roots(&self) -> Result<Vec<Root>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, path, name, settings_json, paused, created_at, last_run_at
             FROM roots ORDER BY id",
        )?;
        let rows = stmt.query_map([], row_to_root)?;
        rows.collect()
    }

    pub fn get_root(&self, id: i64) -> Result<Option<Root>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, path, name, settings_json, paused, created_at, last_run_at
             FROM roots WHERE id = ?1",
            [id],
            row_to_root,
        )
        .optional()
    }

    pub fn update_root(
        &self,
        id: i64,
        settings: Option<&RootSettings>,
        paused: Option<bool>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        if let Some(settings) = settings {
            let json = serde_json::to_string(settings).unwrap();
            conn.execute(
                "UPDATE roots SET settings_json = ?2 WHERE id = ?1",
                params![id, json],
            )?;
        }
        if let Some(paused) = paused {
            conn.execute(
                "UPDATE roots SET paused = ?2 WHERE id = ?1",
                params![id, paused],
            )?;
        }
        Ok(())
    }

    pub fn set_last_run_at(&self, id: i64, at: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE roots SET last_run_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    pub fn remove_root(&self, id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM roots WHERE id = ?1", [id])?;
        Ok(())
    }

    // -- rules --------------------------------------------------------------

    pub fn set_rules(&self, root_id: i64, rules: &[Rule]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM rules WHERE root_id = ?1", [root_id])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO rules (root_id, pattern, match_kind, action) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for rule in rules {
                let match_kind = match rule.match_kind {
                    cider_ipc::MatchKind::Path => "path",
                    cider_ipc::MatchKind::Glob => "glob",
                };
                let action = match rule.action {
                    cider_ipc::RuleAction::Include => "include",
                    cider_ipc::RuleAction::Exclude => "exclude",
                };
                stmt.execute(params![root_id, rule.pattern, match_kind, action])?;
            }
        }
        tx.commit()
    }

    pub fn get_rules(&self, root_id: i64) -> Result<Vec<Rule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT pattern, match_kind, action FROM rules WHERE root_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([root_id], |row| {
            let pattern: String = row.get(0)?;
            let match_kind: String = row.get(1)?;
            let action: String = row.get(2)?;
            Ok(Rule {
                pattern,
                match_kind: if match_kind == "glob" {
                    cider_ipc::MatchKind::Glob
                } else {
                    cider_ipc::MatchKind::Path
                },
                action: if action == "include" {
                    cider_ipc::RuleAction::Include
                } else {
                    cider_ipc::RuleAction::Exclude
                },
            })
        })?;
        rows.collect()
    }

    // -- entries ------------------------------------------------------------

    pub fn upsert_entries(&self, root_id: i64, rows: &[EntryRow], scanned_at: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO entries
                   (root_id, rel_path, is_dir, size, mtime_ns, on_disk_size, state, reason, scanned_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(root_id, rel_path) DO UPDATE SET
                   is_dir = excluded.is_dir, size = excluded.size, mtime_ns = excluded.mtime_ns,
                   on_disk_size = excluded.on_disk_size, state = excluded.state,
                   reason = excluded.reason, scanned_at = excluded.scanned_at",
            )?;
            for row in rows {
                stmt.execute(params![
                    root_id,
                    row.rel_path,
                    row.is_dir,
                    row.size,
                    row.mtime_ns,
                    row.on_disk_size,
                    state_str(row.state),
                    row.reason,
                    scanned_at,
                ])?;
            }
        }
        tx.commit()
    }

    /// Remove entries not seen by the scan that started at `scanned_at`.
    pub fn prune_stale_entries(&self, root_id: i64, scanned_at: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM entries WHERE root_id = ?1 AND scanned_at < ?2",
            params![root_id, scanned_at],
        )
    }

    /// Force every row at or under `rel_prefix` to Excluded (safety-policy
    /// decontamination: stale Ready rows under a newly protected path must
    /// never reach the planner).
    pub fn mark_prefix_excluded(
        &self,
        root_id: i64,
        rel_prefix: &str,
        reason: &str,
    ) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let child_start = format!("{rel_prefix}/");
        let child_end = format!("{rel_prefix}/\u{10FFFF}");
        conn.execute(
            "UPDATE entries SET state = 'excluded', reason = ?4
             WHERE root_id = ?1 AND state != 'excluded'
               AND (rel_path = ?2 OR (rel_path >= ?3 AND rel_path < ?5))",
            params![root_id, rel_prefix, child_start, reason, child_end],
        )
    }

    /// Demote these rows to Wont if they are Ready; other states (compressed,
    /// error, …) are left for their own handling.
    pub fn mark_ready_as_wont(
        &self,
        root_id: i64,
        rel_paths: &[String],
        reason: &str,
    ) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut changed = 0;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE entries SET state = 'wont', reason = ?3
                 WHERE root_id = ?1 AND rel_path = ?2 AND state = 'ready'",
            )?;
            for rel in rel_paths {
                changed += stmt.execute(params![root_id, rel, reason])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn files_with_reason(
        &self,
        root_id: i64,
        state: EntryState,
        reason: &str,
    ) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT rel_path FROM entries
             WHERE root_id = ?1 AND is_dir = 0 AND state = ?2 AND reason = ?3
             ORDER BY rel_path",
        )?;
        let rows = stmt.query_map(params![root_id, state_str(state), reason], |row| row.get(0))?;
        rows.collect()
    }

    /// Scoped variant for incremental scans: prunes only rows at or under
    /// `rel_prefix`.
    pub fn prune_stale_entries_under(
        &self,
        root_id: i64,
        rel_prefix: &str,
        scanned_at: i64,
    ) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let child_start = format!("{rel_prefix}/");
        let child_end = format!("{rel_prefix}/\u{10FFFF}");
        conn.execute(
            "DELETE FROM entries WHERE root_id = ?1 AND scanned_at < ?2
             AND (rel_path = ?3 OR (rel_path >= ?4 AND rel_path < ?5))",
            params![root_id, scanned_at, rel_prefix, child_start, child_end],
        )
    }

    pub fn update_entry_state(
        &self,
        root_id: i64,
        rel_path: &str,
        state: EntryState,
        reason: Option<&str>,
        on_disk_size: Option<u64>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        match on_disk_size {
            Some(on_disk) => conn.execute(
                "UPDATE entries SET state = ?3, reason = ?4, on_disk_size = ?5
                 WHERE root_id = ?1 AND rel_path = ?2",
                params![root_id, rel_path, state_str(state), reason, on_disk],
            )?,
            None => conn.execute(
                "UPDATE entries SET state = ?3, reason = ?4
                 WHERE root_id = ?1 AND rel_path = ?2",
                params![root_id, rel_path, state_str(state), reason],
            )?,
        };
        Ok(())
    }

    pub fn query_entries(&self, params: &CatalogQueryParams) -> Result<(Vec<Entry>, Option<String>)> {
        let conn = self.conn.lock().unwrap();
        let mut sql = String::from(
            "SELECT rel_path, is_dir, size, on_disk_size, mtime_ns, state, reason
             FROM entries WHERE root_id = :root_id",
        );
        if params.prefix.is_some() {
            sql.push_str(" AND rel_path >= :prefix AND rel_path < :prefix_end");
        }
        if params.state.is_some() {
            sql.push_str(" AND state = :state");
        }
        if params.cursor.is_some() {
            sql.push_str(" AND rel_path > :cursor");
        }
        sql.push_str(" ORDER BY rel_path LIMIT :limit");

        let mut stmt = conn.prepare(&sql)?;
        let prefix = params.prefix.clone().unwrap_or_default();
        // '\u{10FFFF}' sorts after every valid path byte sequence.
        let prefix_end = format!("{prefix}\u{10FFFF}");
        let state = params.state.map(state_str);
        let limit = i64::from(params.limit.min(5000));

        let mut named: Vec<(&str, &dyn rusqlite::ToSql)> =
            vec![(":root_id", &params.root_id), (":limit", &limit)];
        if params.prefix.is_some() {
            named.push((":prefix", &prefix));
            named.push((":prefix_end", &prefix_end));
        }
        if let Some(ref s) = state {
            named.push((":state", s));
        }
        if let Some(ref cursor) = params.cursor {
            named.push((":cursor", cursor));
        }

        let rows = stmt.query_map(named.as_slice(), |row| {
            let state: String = row.get(5)?;
            Ok(Entry {
                rel_path: row.get(0)?,
                is_dir: row.get(1)?,
                size: row.get::<_, i64>(2)? as u64,
                on_disk_size: row.get::<_, i64>(3)? as u64,
                mtime_ns: row.get(4)?,
                state: state_from_str(&state),
                reason: row.get(6)?,
            })
        })?;
        let entries: Vec<Entry> = rows.collect::<Result<_>>()?;
        let next_cursor = if entries.len() as i64 == limit {
            entries.last().map(|e| e.rel_path.clone())
        } else {
            None
        };
        Ok((entries, next_cursor))
    }

    pub fn root_stats(&self, root_id: i64) -> Result<RootStats> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT state, COUNT(*), COALESCE(SUM(size), 0), COALESCE(SUM(on_disk_size), 0)
             FROM entries WHERE root_id = ?1 AND is_dir = 0 GROUP BY state",
        )?;
        let mut stats = RootStats::default();
        let rows = stmt.query_map([root_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as u64,
                row.get::<_, i64>(2)? as u64,
                row.get::<_, i64>(3)? as u64,
            ))
        })?;
        for row in rows {
            let (state, count, logical, physical) = row?;
            stats.files += count;
            stats.logical_bytes += logical;
            stats.physical_bytes += physical;
            match state_from_str(&state) {
                EntryState::Compressed => stats.compressed_files += count,
                EntryState::Ready => stats.ready_files += count,
                EntryState::Wont => stats.wont_files += count,
                EntryState::Excluded => stats.excluded_files += count,
                EntryState::Error => stats.error_files += count,
            }
        }
        Ok(stats)
    }

    /// Files eligible for a compress plan: state = ready, non-dir.
    pub fn candidate_files(&self, root_id: i64, state: EntryState) -> Result<Vec<CandidateFile>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT rel_path, size, mtime_ns FROM entries
             WHERE root_id = ?1 AND is_dir = 0 AND state = ?2 ORDER BY rel_path",
        )?;
        let rows = stmt.query_map(params![root_id, state_str(state)], |row| {
            Ok(CandidateFile {
                rel_path: row.get(0)?,
                size: row.get::<_, i64>(1)? as u64,
                mtime_ns: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    // -- runs ---------------------------------------------------------------

    pub fn insert_run(&self, root_id: Option<i64>, trigger: JobTrigger) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let trigger = match trigger {
            JobTrigger::Manual => "manual",
            JobTrigger::Schedule => "schedule",
        };
        conn.execute(
            "INSERT INTO runs (root_id, trigger, started_at) VALUES (?1, ?2, ?3)",
            params![root_id, trigger, now_secs()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_run(&self, run_id: i64, status: &str, summary: &RunSummary) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs SET finished_at = ?2, status = ?3, files_seen = ?4,
                files_compressed = ?5, files_skipped = ?6, bytes_logical = ?7,
                bytes_before = ?8, bytes_after = ?9, error_count = ?10
             WHERE id = ?1",
            params![
                run_id,
                now_secs(),
                status,
                summary.files_seen,
                summary.files_compressed,
                summary.files_skipped,
                summary.bytes_logical,
                summary.bytes_before,
                summary.bytes_after,
                summary.error_count,
            ],
        )?;
        Ok(())
    }

    // -- audit trail (incident P2) -------------------------------------------

    pub fn insert_audit_batch(&self, rows: &[AuditRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO audit_log
                   (run_id, root_id, at, path, action, reason, old_inode, new_inode,
                    size, algorithm, policy_version, db_marker, open_at_preflight)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            let at = now_secs();
            for row in rows {
                stmt.execute(params![
                    row.run_id,
                    row.root_id,
                    at,
                    row.path,
                    row.action,
                    row.reason,
                    row.old_inode.map(|i| i as i64),
                    row.new_inode.map(|i| i as i64),
                    row.size.map(|s| s as i64),
                    row.algorithm,
                    crate::protected::POLICY_VERSION,
                    row.db_marker,
                    row.open_at_preflight,
                ])?;
            }
        }
        tx.commit()
    }

    pub fn list_audit(
        &self,
        run_id: Option<i64>,
        action: Option<&str>,
        limit: u32,
    ) -> Result<Vec<AuditRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, run_id, root_id, at, path, action, reason, old_inode, new_inode,
                    size, algorithm, policy_version, db_marker, open_at_preflight
             FROM audit_log
             WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR action = ?2)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![run_id, action, limit], |row| {
            Ok(AuditRecord {
                id: row.get(0)?,
                run_id: row.get(1)?,
                root_id: row.get(2)?,
                at: row.get(3)?,
                path: row.get(4)?,
                action: row.get(5)?,
                reason: row.get(6)?,
                old_inode: row.get::<_, Option<i64>>(7)?.map(|i| i as u64),
                new_inode: row.get::<_, Option<i64>>(8)?.map(|i| i as u64),
                size: row.get::<_, Option<i64>>(9)?.map(|s| s as u64),
                algorithm: row.get(10)?,
                policy_version: row.get(11)?,
                db_marker: row.get(12)?,
                open_at_preflight: row.get(13)?,
            })
        })?;
        rows.collect()
    }

    /// Drop audit rows older than the retention window.
    pub fn prune_audit(&self, older_than_secs: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM audit_log WHERE at < ?1",
            [now_secs() - older_than_secs],
        )
    }

    /// Crash recovery (design §9): runs left 'running' by a dead agent are
    /// closed out as 'interrupted' at startup. Files are safe either way —
    /// the library's atomicity guarantees that — this is bookkeeping.
    pub fn mark_orphaned_runs(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE runs SET status = 'interrupted', finished_at = ?1 WHERE status = 'running'",
            [now_secs()],
        )
    }

    pub fn insert_run_error(&self, run_id: i64, path: &str, message: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO run_errors (run_id, path, message) VALUES (?1, ?2, ?3)",
            params![run_id, path, message],
        )?;
        Ok(())
    }

    pub fn insert_snapshot(&self, root_id: i64, logical: u64, physical: u64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO snapshots (root_id, taken_at, logical_bytes, physical_bytes)
             VALUES (?1, ?2, ?3, ?4)",
            params![root_id, now_secs(), logical, physical],
        )?;
        Ok(())
    }

    pub fn list_runs(&self, root_id: Option<i64>, limit: u32) -> Result<Vec<RunRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, root_id, trigger, started_at, finished_at, status, files_seen,
                    files_compressed, files_skipped, bytes_logical, bytes_before,
                    bytes_after, error_count
             FROM runs WHERE (?1 IS NULL OR root_id = ?1)
             ORDER BY started_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![root_id, limit], |row| {
            Ok(RunRecord {
                id: row.get(0)?,
                root_id: row.get(1)?,
                trigger: row.get(2)?,
                started_at: row.get(3)?,
                finished_at: row.get(4)?,
                status: row.get(5)?,
                files_seen: row.get::<_, i64>(6)? as u64,
                files_compressed: row.get::<_, i64>(7)? as u64,
                files_skipped: row.get::<_, i64>(8)? as u64,
                bytes_logical: row.get::<_, i64>(9)? as u64,
                bytes_before: row.get::<_, i64>(10)? as u64,
                bytes_after: row.get::<_, i64>(11)? as u64,
                error_count: row.get::<_, i64>(12)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn list_snapshots(&self, root_id: Option<i64>, limit: u32) -> Result<Vec<SnapshotRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT root_id, taken_at, logical_bytes, physical_bytes
             FROM snapshots WHERE (?1 IS NULL OR root_id = ?1)
             ORDER BY taken_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![root_id, limit], |row| {
            Ok(SnapshotRecord {
                root_id: row.get(0)?,
                taken_at: row.get(1)?,
                logical_bytes: row.get::<_, i64>(2)? as u64,
                physical_bytes: row.get::<_, i64>(3)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn list_run_errors(&self, run_id: i64, limit: u32) -> Result<Vec<RunErrorRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, message FROM run_errors WHERE run_id = ?1 LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![run_id, limit], |row| {
            Ok(RunErrorRecord {
                path: row.get(0)?,
                message: row.get(1)?,
            })
        })?;
        rows.collect()
    }

    // -- volumes ------------------------------------------------------------

    pub fn insert_volume_snapshot(&self, mount_point: &str, snap: &VolumeSnapshot) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let top_json = serde_json::to_string(&snap.top_uncompressed).unwrap();
        conn.execute(
            "INSERT INTO volume_snapshots
               (mount_point, taken_at, files, compressed_files, logical_bytes,
                physical_bytes, free_bytes, partial, skipped_dirs, top_uncompressed_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                mount_point,
                snap.taken_at,
                snap.files,
                snap.compressed_files,
                snap.logical_bytes,
                snap.physical_bytes,
                snap.free_bytes,
                snap.partial,
                snap.skipped_dirs,
                top_json,
            ],
        )?;
        Ok(())
    }

    pub fn latest_volume_snapshot(&self, mount_point: &str) -> Result<Option<VolumeSnapshot>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT taken_at, files, compressed_files, logical_bytes, physical_bytes,
                    free_bytes, partial, skipped_dirs, top_uncompressed_json
             FROM volume_snapshots WHERE mount_point = ?1
             ORDER BY taken_at DESC LIMIT 1",
            [mount_point],
            |row| {
                let top_json: String = row.get(8)?;
                let top_uncompressed: Vec<DirUsage> =
                    serde_json::from_str(&top_json).unwrap_or_default();
                Ok(VolumeSnapshot {
                    taken_at: row.get(0)?,
                    files: row.get::<_, i64>(1)? as u64,
                    compressed_files: row.get::<_, i64>(2)? as u64,
                    logical_bytes: row.get::<_, i64>(3)? as u64,
                    physical_bytes: row.get::<_, i64>(4)? as u64,
                    free_bytes: row.get::<_, i64>(5)? as u64,
                    partial: row.get(6)?,
                    skipped_dirs: row.get::<_, i64>(7)? as u64,
                    top_uncompressed,
                })
            },
        )
        .optional()
    }
}

fn row_to_root(row: &rusqlite::Row<'_>) -> Result<Root> {
    let settings_json: String = row.get(3)?;
    Ok(Root {
        id: row.get(0)?,
        path: row.get(1)?,
        name: row.get(2)?,
        settings: serde_json::from_str(&settings_json).unwrap_or_default(),
        paused: row.get(4)?,
        created_at: row.get(5)?,
        last_run_at: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cider_ipc::{MatchKind, RuleAction};

    fn sample_entries() -> Vec<EntryRow> {
        vec![
            EntryRow {
                rel_path: "a.txt".into(),
                is_dir: false,
                size: 100,
                mtime_ns: 1,
                on_disk_size: 100,
                state: EntryState::Ready,
                reason: None,
            },
            EntryRow {
                rel_path: "sub".into(),
                is_dir: true,
                size: 0,
                mtime_ns: 1,
                on_disk_size: 0,
                state: EntryState::Ready,
                reason: None,
            },
            EntryRow {
                rel_path: "sub/b.txt".into(),
                is_dir: false,
                size: 200,
                mtime_ns: 1,
                on_disk_size: 50,
                state: EntryState::Compressed,
                reason: None,
            },
        ]
    }

    #[test]
    fn roots_round_trip() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        assert_eq!(catalog.list_roots().unwrap(), vec![root.clone()]);

        catalog.update_root(root.id, None, Some(true)).unwrap();
        assert!(catalog.get_root(root.id).unwrap().unwrap().paused);

        catalog.remove_root(root.id).unwrap();
        assert!(catalog.list_roots().unwrap().is_empty());
    }

    #[test]
    fn entries_query_and_stats() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        catalog.upsert_entries(root.id, &sample_entries(), 10).unwrap();

        let stats = catalog.root_stats(root.id).unwrap();
        assert_eq!(stats.files, 2);
        assert_eq!(stats.compressed_files, 1);
        assert_eq!(stats.ready_files, 1);
        assert_eq!(stats.logical_bytes, 300);
        assert_eq!(stats.physical_bytes, 150);

        let (entries, cursor) = catalog
            .query_entries(&CatalogQueryParams {
                root_id: root.id,
                prefix: Some("sub".into()),
                state: None,
                cursor: None,
                limit: 100,
            })
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(cursor.is_none());

        let candidates = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].rel_path, "a.txt");
    }

    #[test]
    fn stale_entries_pruned() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        catalog.upsert_entries(root.id, &sample_entries(), 10).unwrap();
        // Rescan sees only one entry.
        catalog
            .upsert_entries(root.id, &sample_entries()[..1], 20)
            .unwrap();
        let pruned = catalog.prune_stale_entries(root.id, 20).unwrap();
        assert_eq!(pruned, 2);
        assert_eq!(catalog.root_stats(root.id).unwrap().files, 1);
    }

    #[test]
    fn pagination_cursor() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        catalog.upsert_entries(root.id, &sample_entries(), 10).unwrap();

        let (page1, cursor) = catalog
            .query_entries(&CatalogQueryParams {
                root_id: root.id,
                prefix: None,
                state: None,
                cursor: None,
                limit: 2,
            })
            .unwrap();
        assert_eq!(page1.len(), 2);
        let cursor = cursor.expect("full page yields cursor");

        let (page2, cursor2) = catalog
            .query_entries(&CatalogQueryParams {
                root_id: root.id,
                prefix: None,
                state: None,
                cursor: Some(cursor),
                limit: 2,
            })
            .unwrap();
        assert_eq!(page2.len(), 1);
        assert!(cursor2.is_none());
    }

    #[test]
    fn mark_prefix_excluded_decontaminates() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        let rows = vec![
            EntryRow {
                rel_path: "Chrome/Default/History".into(),
                is_dir: false,
                size: 100,
                mtime_ns: 1,
                on_disk_size: 100,
                state: EntryState::Ready,
                reason: None,
            },
            EntryRow {
                rel_path: "Chrome".into(),
                is_dir: true,
                size: 0,
                mtime_ns: 1,
                on_disk_size: 0,
                state: EntryState::Ready,
                reason: None,
            },
            EntryRow {
                rel_path: "Chromium-lookalike/file".into(),
                is_dir: false,
                size: 100,
                mtime_ns: 1,
                on_disk_size: 100,
                state: EntryState::Ready,
                reason: None,
            },
        ];
        catalog.upsert_entries(root.id, &rows, 10).unwrap();

        let changed = catalog
            .mark_prefix_excluded(root.id, "Chrome", "protected")
            .unwrap();
        assert_eq!(changed, 2, "the dir and its child, not the lookalike");

        let ready = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].rel_path, "Chromium-lookalike/file");
    }

    #[test]
    fn mark_ready_as_wont_leaves_other_states_alone() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        let row = |rel: &str, state, reason: Option<&str>| EntryRow {
            rel_path: rel.into(),
            is_dir: false,
            size: 100,
            mtime_ns: 1,
            on_disk_size: 100,
            state,
            reason: reason.map(str::to_owned),
        };
        let rows = vec![
            row("ready", EntryState::Ready, None),
            row("compressed", EntryState::Compressed, None),
            row("orphan", EntryState::Error, Some("flag cleared")),
            row("other", EntryState::Ready, None),
        ];
        catalog.upsert_entries(root.id, &rows, 10).unwrap();

        let paths = ["ready", "compressed", "orphan", "missing"].map(String::from);
        let changed = catalog
            .mark_ready_as_wont(root.id, &paths, "symlink target")
            .unwrap();
        assert_eq!(changed, 1);
        let ready = catalog.candidate_files(root.id, EntryState::Ready).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].rel_path, "other");
        assert_eq!(
            catalog
                .files_with_reason(root.id, EntryState::Wont, "symlink target")
                .unwrap(),
            ["ready"]
        );
        assert_eq!(
            catalog
                .files_with_reason(root.id, EntryState::Error, "flag cleared")
                .unwrap(),
            ["orphan"]
        );
    }

    #[test]
    fn rules_and_runs_round_trip() {
        let catalog = Catalog::open_in_memory().unwrap();
        let root = catalog
            .add_root("/tmp/x", "x", &RootSettings::default())
            .unwrap();
        let rules = vec![Rule {
            pattern: "**/node_modules/**".into(),
            match_kind: MatchKind::Glob,
            action: RuleAction::Exclude,
        }];
        catalog.set_rules(root.id, &rules).unwrap();
        assert_eq!(catalog.get_rules(root.id).unwrap(), rules);

        let run_id = catalog.insert_run(Some(root.id), JobTrigger::Manual).unwrap();
        catalog.insert_run_error(run_id, "/tmp/x/a", "boom").unwrap();
        let summary = RunSummary {
            run_id,
            files_seen: 3,
            ..Default::default()
        };
        catalog.finish_run(run_id, "finished", &summary).unwrap();
    }

    #[test]
    fn audit_round_trip_and_prune() {
        let catalog = Catalog::open_in_memory().unwrap();
        let rows = vec![
            AuditRow {
                run_id: 7,
                root_id: Some(1),
                path: "/x/a.txt".into(),
                action: "replaced",
                reason: None,
                old_inode: Some(100),
                new_inode: Some(200),
                size: Some(4096),
                algorithm: Some("lzfse".into()),
                db_marker: false,
                open_at_preflight: Some(false),
            },
            AuditRow {
                run_id: 7,
                root_id: Some(1),
                path: "/x/Chrome/History".into(),
                action: "skipped",
                reason: Some("protected: live application data".into()),
                old_inode: Some(300),
                new_inode: None,
                size: None,
                algorithm: Some("lzfse".into()),
                db_marker: false,
                open_at_preflight: Some(true),
            },
        ];
        catalog.insert_audit_batch(&rows).unwrap();

        let all = catalog.list_audit(Some(7), None, 10).unwrap();
        assert_eq!(all.len(), 2);
        let replaced = catalog.list_audit(Some(7), Some("replaced"), 10).unwrap();
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].old_inode, Some(100));
        assert_eq!(replaced[0].new_inode, Some(200));
        assert_eq!(replaced[0].policy_version, crate::protected::POLICY_VERSION);
        let skipped = catalog.list_audit(None, Some("skipped"), 10).unwrap();
        assert_eq!(skipped[0].open_at_preflight, Some(true));
        assert_eq!(
            skipped[0].reason.as_deref(),
            Some("protected: live application data")
        );

        // Nothing is old enough to prune yet; everything is with 0 retention.
        assert_eq!(catalog.prune_audit(3600).unwrap(), 0);
        assert_eq!(catalog.prune_audit(-1).unwrap(), 2);
    }

    #[test]
    fn volume_snapshot_round_trip() {
        let catalog = Catalog::open_in_memory().unwrap();
        let snap = VolumeSnapshot {
            taken_at: 123,
            files: 10,
            compressed_files: 4,
            logical_bytes: 1000,
            physical_bytes: 600,
            free_bytes: 999,
            partial: true,
            skipped_dirs: 2,
            top_uncompressed: vec![DirUsage {
                path: "/Users/x/big".into(),
                uncompressed_bytes: 400,
            }],
        };
        catalog.insert_volume_snapshot("/", &snap).unwrap();
        assert_eq!(catalog.latest_volume_snapshot("/").unwrap(), Some(snap));
        assert_eq!(catalog.latest_volume_snapshot("/Volumes/X").unwrap(), None);
    }
}
