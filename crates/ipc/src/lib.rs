//! Protocol types shared between the apple-cider agent (`ciderd`) and its clients
//! (the SwiftUI app and the `cider` debug CLI).
//!
//! Transport: JSON-RPC 2.0 over a unix domain socket, one JSON object per line.
//! Server-initiated notifications (method `"event"`) carry [`Event`] payloads.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const PROTOCOL_VERSION: u32 = 1;

/// Method names, so agent and clients can't drift on strings.
pub mod methods {
    pub const HELLO: &str = "hello";
    pub const ROOTS_LIST: &str = "roots.list";
    pub const ROOTS_ADD: &str = "roots.add";
    pub const ROOTS_UPDATE: &str = "roots.update";
    pub const ROOTS_REMOVE: &str = "roots.remove";
    pub const RULES_SET: &str = "rules.set";
    pub const RULES_LIST: &str = "rules.list";
    pub const HISTORY_RUNS: &str = "history.runs";
    pub const HISTORY_SNAPSHOTS: &str = "history.snapshots";
    pub const HISTORY_ERRORS: &str = "history.errors";
    pub const AUDIT_LIST: &str = "audit.list";
    pub const CATALOG_QUERY: &str = "catalog.query";
    pub const CATALOG_RESCAN: &str = "catalog.rescan";
    pub const VOLUMES_LIST: &str = "volumes.list";
    pub const VOLUMES_MEASURE: &str = "volumes.measure";
    pub const JOBS_START: &str = "jobs.start";
    pub const JOBS_PAUSE: &str = "jobs.pause";
    pub const JOBS_RESUME: &str = "jobs.resume";
    pub const JOBS_CANCEL: &str = "jobs.cancel";
    pub const JOBS_LIST: &str = "jobs.list";
    pub const SYSTEM_STATUS: &str = "system.status";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    /// Server → client notification carrying an [`super::Event`].
    pub const EVENT: &str = "event";
}

/// Default socket location: `~/Library/Application Support/AppleCider/agent.sock`.
pub fn default_socket_path() -> PathBuf {
    support_dir().join("agent.sock")
}

/// `~/Library/Application Support/AppleCider`
pub fn support_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME not set");
    PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("AppleCider")
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Algorithm {
    #[default]
    Lzfse,
    Zlib,
    Lzvn,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[derive(Default)]
pub enum Schedule {
    #[default]
    Manual,
    /// Every `hours` hours, counted from the last finished run.
    Interval { hours: u32 },
    Daily { hour: u8, minute: u8 },
    Weekly { weekday: u8, hour: u8, minute: u8 },
    /// Sweep whenever watched files change, after a quiet debounce.
    Continuous,
}


#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct RootSettings {
    pub algorithm: Algorithm,
    /// Only meaningful for ZLIB (1..=12).
    pub zlib_level: u32,
    /// Files compressing to more than this fraction of their size are skipped.
    pub min_ratio: f64,
    /// Verify contents before replacing (design: on by default for unattended runs).
    pub verify: bool,
    /// Skip files modified within this many seconds (quiet window).
    pub quiet_window_secs: u64,
    pub schedule: Schedule,
}

impl Default for RootSettings {
    fn default() -> Self {
        Self {
            algorithm: Algorithm::Lzfse,
            zlib_level: 5,
            min_ratio: 0.95,
            verify: true,
            quiet_window_secs: 15 * 60,
            schedule: Schedule::Manual,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Root {
    pub id: i64,
    pub path: String,
    pub name: String,
    pub settings: RootSettings,
    pub paused: bool,
    pub created_at: i64,
    pub last_run_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    Path,
    Glob,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Include,
    Exclude,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Rule {
    /// Relative path (for `Path`) or glob pattern (for `Glob`).
    pub pattern: String,
    pub match_kind: MatchKind,
    pub action: RuleAction,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Compressed,
    Ready,
    /// Won't compress: empty, too large, hard-linked, unsupported volume, …
    Wont,
    Excluded,
    Error,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Entry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub on_disk_size: u64,
    pub mtime_ns: i64,
    pub state: EntryState,
    pub reason: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RootStats {
    pub files: u64,
    pub compressed_files: u64,
    pub ready_files: u64,
    pub wont_files: u64,
    pub excluded_files: u64,
    pub error_files: u64,
    pub logical_bytes: u64,
    pub physical_bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum JobOp {
    Compress,
    Decompress,
    /// Decompress + recompress with the root's current settings, one batch at
    /// a time (algorithm change).
    Migrate,
    Measure,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Cancelled,
    Finished,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum JobTrigger {
    Manual,
    Schedule,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct JobInfo {
    pub id: u64,
    pub root_id: Option<i64>,
    pub op: JobOp,
    pub trigger: JobTrigger,
    pub state: JobState,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct JobProgress {
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RunSummary {
    pub run_id: i64,
    pub files_seen: u64,
    pub files_compressed: u64,
    pub files_skipped: u64,
    pub bytes_logical: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub error_count: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RunRecord {
    pub id: i64,
    pub root_id: Option<i64>,
    pub trigger: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub status: String,
    pub files_seen: u64,
    pub files_compressed: u64,
    pub files_skipped: u64,
    pub bytes_logical: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub error_count: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct SnapshotRecord {
    pub root_id: i64,
    pub taken_at: i64,
    pub logical_bytes: u64,
    pub physical_bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RunErrorRecord {
    pub path: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct HistoryParams {
    #[serde(default)]
    pub root_id: Option<i64>,
    #[serde(default = "default_history_limit")]
    pub limit: u32,
}

fn default_history_limit() -> u32 {
    200
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct RunIdParams {
    pub run_id: i64,
}

/// One row of the compression audit trail: every file replacement (with old
/// and new inode), every safety skip, and every error.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct AuditRecord {
    pub id: i64,
    pub run_id: i64,
    pub root_id: Option<i64>,
    pub at: i64,
    pub path: String,
    pub action: String,
    pub reason: Option<String>,
    pub old_inode: Option<u64>,
    pub new_inode: Option<u64>,
    pub size: Option<u64>,
    pub algorithm: Option<String>,
    pub policy_version: u32,
    pub db_marker: bool,
    pub open_at_preflight: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct AuditListParams {
    #[serde(default)]
    pub run_id: Option<i64>,
    /// Filter: "replaced" | "skipped" | "error".
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default = "default_history_limit")]
    pub limit: u32,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct DirUsage {
    pub path: String,
    pub uncompressed_bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct VolumeSnapshot {
    pub taken_at: i64,
    pub files: u64,
    pub compressed_files: u64,
    pub logical_bytes: u64,
    pub physical_bytes: u64,
    pub free_bytes: u64,
    /// True when parts of the volume were unreadable (no Full Disk Access).
    pub partial: bool,
    pub skipped_dirs: u64,
    pub top_uncompressed: Vec<DirUsage>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct VolumeStatus {
    pub mount_point: String,
    pub name: String,
    pub fs_type: String,
    pub supports_compression: bool,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub latest_snapshot: Option<VolumeSnapshot>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct SystemStatus {
    pub agent_version: String,
    pub protocol_version: u32,
    pub on_ac_power: bool,
    pub jobs: Vec<JobInfo>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Hello {
    pub agent_version: String,
    pub protocol_version: u32,
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RootsAddParams {
    pub path: String,
    #[serde(default)]
    pub settings: Option<RootSettings>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RootsUpdateParams {
    pub root_id: i64,
    #[serde(default)]
    pub settings: Option<RootSettings>,
    #[serde(default)]
    pub paused: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct RootIdParams {
    pub root_id: i64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct RulesSetParams {
    pub root_id: i64,
    pub rules: Vec<Rule>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct CatalogQueryParams {
    pub root_id: i64,
    /// Only entries whose rel_path starts with this prefix.
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub state: Option<EntryState>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default = "default_query_limit")]
    pub limit: u32,
}

fn default_query_limit() -> u32 {
    500
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct CatalogQueryResult {
    pub entries: Vec<Entry>,
    pub next_cursor: Option<String>,
    pub stats: RootStats,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct JobsStartParams {
    pub op: JobOp,
    #[serde(default)]
    pub root_id: Option<i64>,
    /// For `Measure`: the mount point to measure.
    #[serde(default)]
    pub mount_point: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct JobIdParams {
    pub job_id: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct VolumesMeasureParams {
    pub mount_point: String,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    ScanStarted { root_id: i64 },
    ScanProgress { root_id: i64, files_seen: u64 },
    ScanFinished { root_id: i64, stats: RootStats },
    JobQueued { job: JobInfo },
    JobStateChanged { job_id: u64, state: JobState },
    FileStarted { job_id: u64, path: String, size: u64 },
    FileProgress { job_id: u64, path: String, done: u64, size: u64 },
    FileDone { job_id: u64, path: String },
    FileSkipped { job_id: u64, path: String, reason: String },
    JobError { job_id: u64, path: Option<String>, message: String },
    UnitDone { job_id: u64, progress: JobProgress },
    JobFinished { job_id: u64, state: JobState, summary: RunSummary },
    MeasureProgress { job_id: u64, mount_point: String, files_seen: u64 },
    VolumeSnapshotTaken { mount_point: String, snapshot: VolumeSnapshot },
    /// Forward compatibility: an event this client version doesn't know about.
    /// Without this, a newer agent would kill an older client's event stream.
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// JSON-RPC framing
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Request {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl Request {
    pub fn new(id: u64, method: &str, params: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            method: method.to_owned(),
            params,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

pub mod error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
    /// Application errors (bad path, unknown root, unsupported volume, …).
    pub const APP: i64 = -32000;
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Response {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Server → client notification (no id).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    pub params: serde_json::Value,
}

impl Notification {
    pub fn event(event: &Event) -> Self {
        Self {
            jsonrpc: "2.0".to_owned(),
            method: methods::EVENT.to_owned(),
            params: serde_json::to_value(event).expect("Event serializes"),
        }
    }
}

/// Anything the server may send on the wire.
#[derive(Clone, PartialEq, Debug)]
pub enum ServerMessage {
    Response(Response),
    Event(Event),
}

impl ServerMessage {
    pub fn parse(line: &str) -> Result<Self, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(line)?;
        if value.get("id").is_some() {
            Ok(ServerMessage::Response(serde_json::from_value(value)?))
        } else {
            let notification: Notification = serde_json::from_value(value)?;
            Ok(ServerMessage::Event(serde_json::from_value(
                notification.params,
            )?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_round_trip() {
        let event = Event::FileSkipped {
            job_id: 7,
            path: "/tmp/x".into(),
            reason: "Other hard links exist to file".into(),
        };
        let line = serde_json::to_string(&Notification::event(&event)).unwrap();
        match ServerMessage::parse(&line).unwrap() {
            ServerMessage::Event(parsed) => assert_eq!(parsed, event),
            other => panic!("expected event, got {other:?}"),
        }
    }

    #[test]
    fn response_round_trip() {
        let response = Response::ok(3, serde_json::json!({"agent_version": "0.1.0"}));
        let line = serde_json::to_string(&response).unwrap();
        match ServerMessage::parse(&line).unwrap() {
            ServerMessage::Response(parsed) => assert_eq!(parsed, response),
            other => panic!("expected response, got {other:?}"),
        }
    }

    #[test]
    fn unknown_event_type_tolerated() {
        let line = r#"{"jsonrpc":"2.0","method":"event","params":{"type":"brand_new_event","x":1}}"#;
        match ServerMessage::parse(line).unwrap() {
            ServerMessage::Event(Event::Unknown) => {}
            other => panic!("expected Unknown event, got {other:?}"),
        }
    }

    #[test]
    fn settings_defaults_match_design() {
        let settings = RootSettings::default();
        assert_eq!(settings.algorithm, Algorithm::Lzfse);
        assert!((settings.min_ratio - 0.95).abs() < f64::EPSILON);
        assert!(settings.verify);
        assert_eq!(settings.quiet_window_secs, 900);
    }

    #[test]
    fn schedule_serializes_tagged() {
        let schedule = Schedule::Daily { hour: 3, minute: 0 };
        let json = serde_json::to_string(&schedule).unwrap();
        assert_eq!(json, r#"{"kind":"daily","hour":3,"minute":0}"#);
    }
}
