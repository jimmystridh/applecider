//! cider: debug CLI for the apple-cider agent. Speaks the exact protocol the
//! desktop app uses, so the agent is testable without the GUI (design §8).

use cider_ipc::{methods, Event, Request, ServerMessage};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, LineWriter, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
cider — talk to the apple-cider agent (ciderd)

USAGE:
  cider hello                         agent + protocol version
  cider status                        power, jobs, versions
  cider roots                         list managed locations
  cider roots add <path>              add a managed location (starts a scan)
  cider roots remove <id>             remove a managed location
  cider roots pause <id> | resume <id>
  cider scan <root_id>                force a fast-pass rescan
  cider query <root_id> [state]       list catalog entries (state: compressed|ready|wont|excluded|error)
  cider compress <root_id> [--wait]   start a compress job
  cider decompress <root_id> [--wait] start a decompress job
  cider migrate <root_id> [--wait]    re-compress with current settings (algorithm change)
  cider history [root_id]             recent runs
  cider audit [run_id] [action]       audit trail (action: replaced|skipped|error)
  cider rules <root_id>               list selection rules
  cider measure <mount> [--wait]      measure a volume (e.g. /)
  cider volumes                       list volumes with latest snapshots
  cider jobs                          list jobs
  cider pause|resume|cancel <job_id>  control a job
  cider watch                         stream events

Socket: $CIDER_SOCKET or ~/Library/Application Support/AppleCider/agent.sock";

struct Client {
    reader: BufReader<UnixStream>,
    writer: LineWriter<UnixStream>,
    next_id: u64,
}

impl Client {
    fn connect() -> Result<Self, String> {
        let path = std::env::var_os("CIDER_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(cider_ipc::default_socket_path);
        let stream = UnixStream::connect(&path).map_err(|e| {
            format!(
                "cannot connect to agent at {} ({e}) — is ciderd running?",
                path.display()
            )
        })?;
        Ok(Self {
            reader: BufReader::new(stream.try_clone().map_err(|e| e.to_string())?),
            writer: LineWriter::new(stream),
            next_id: 1,
        })
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method, params);
        serde_json::to_writer(&mut self.writer, &request).map_err(|e| e.to_string())?;
        self.writer.write_all(b"\n").map_err(|e| e.to_string())?;
        loop {
            match self.read_message()? {
                ServerMessage::Response(response) => {
                    if let Some(error) = response.error {
                        return Err(error.message);
                    }
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                ServerMessage::Event(event) => print_event(&event),
            }
        }
    }

    fn read_message(&mut self) -> Result<ServerMessage, String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("agent closed the connection".into());
        }
        ServerMessage::parse(&line).map_err(|e| e.to_string())
    }

    /// Subscribe and stream events; if `until_job` is set, stop when that job
    /// finishes (and use its final state as the exit hint).
    fn stream_events(&mut self, until_job: Option<u64>) -> Result<(), String> {
        self.request(methods::EVENTS_SUBSCRIBE, Value::Null)?;
        loop {
            if let ServerMessage::Event(event) = self.read_message()? {
                print_event(&event);
                if let (Some(target), Event::JobFinished { job_id, .. }) = (until_job, &event) {
                    if *job_id == target {
                        return Ok(());
                    }
                }
            }
        }
    }
}

fn print_event(event: &Event) {
    match event {
        Event::ScanStarted { root_id } => println!("scan started (root {root_id})"),
        Event::ScanProgress { root_id, files_seen } => {
            println!("scan progress (root {root_id}): {files_seen} files")
        }
        Event::ScanFinished { root_id, stats } => println!(
            "scan finished (root {root_id}): {} files, {} compressed, {} ready",
            stats.files, stats.compressed_files, stats.ready_files
        ),
        Event::JobQueued { job } => println!("job {} queued: {:?} {:?}", job.id, job.op, job.trigger),
        Event::JobStateChanged { job_id, state } => println!("job {job_id}: {state:?}"),
        Event::FileStarted { path, size, .. } => println!("  compressing {path} ({size} B)"),
        Event::FileProgress { .. } => {}
        Event::FileDone { path, .. } => println!("  done {path}"),
        Event::FileSkipped { path, reason, .. } => println!("  skipped {path}: {reason}"),
        Event::JobError { path, message, .. } => match path {
            Some(path) => eprintln!("  ERROR {path}: {message}"),
            None => eprintln!("  ERROR: {message}"),
        },
        Event::UnitDone { progress, .. } => println!(
            "  unit done: {}/{} files, {}/{} bytes",
            progress.files_done, progress.files_total, progress.bytes_done, progress.bytes_total
        ),
        Event::JobFinished { job_id, state, summary } => println!(
            "job {job_id} {state:?}: {} compressed, {} skipped, {} → {} bytes on disk, {} errors",
            summary.files_compressed,
            summary.files_skipped,
            summary.bytes_before,
            summary.bytes_after,
            summary.error_count
        ),
        Event::MeasureProgress {
            mount_point,
            files_seen,
            ..
        } => println!("measuring {mount_point}: {files_seen} files"),
        Event::Unknown => {}
        Event::VolumeSnapshotTaken { mount_point, snapshot } => {
            let saved = snapshot.logical_bytes.saturating_sub(snapshot.physical_bytes);
            println!(
                "volume {mount_point}: {} files, {} compressed, saving {} bytes{}",
                snapshot.files,
                snapshot.compressed_files,
                saved,
                if snapshot.partial { " (partial)" } else { "" }
            );
        }
    }
}

fn pretty(value: &Value) {
    println!("{}", serde_json::to_string_pretty(value).unwrap());
}

fn start_job(client: &mut Client, params: Value, wait: bool) -> Result<(), String> {
    // Subscribe *before* starting so no events are missed.
    if wait {
        client.request(methods::EVENTS_SUBSCRIBE, Value::Null)?;
    }
    let job = client.request(methods::JOBS_START, params)?;
    let job_id = job["id"].as_u64().ok_or("agent returned no job id")?;
    println!("job {job_id} queued");
    if wait {
        loop {
            if let ServerMessage::Event(event) = client.read_message()? {
                print_event(&event);
                if matches!(&event, Event::JobFinished { job_id: id, .. } if *id == job_id) {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let wait = args.iter().any(|a| a == "--wait");
    let args: Vec<&str> = args.iter().map(String::as_str).filter(|a| *a != "--wait").collect();

    let Some(&command) = args.first() else {
        println!("{USAGE}");
        return Ok(());
    };
    let mut client = Client::connect()?;

    match (command, args.get(1).copied(), args.get(2).copied()) {
        ("hello", None, _) => pretty(&client.request(methods::HELLO, Value::Null)?),
        ("status", None, _) => pretty(&client.request(methods::SYSTEM_STATUS, Value::Null)?),
        ("roots", None, _) => pretty(&client.request(methods::ROOTS_LIST, Value::Null)?),
        ("roots", Some("add"), Some(path)) => {
            let root = client.request(methods::ROOTS_ADD, json!({ "path": path }))?;
            println!("added root {} ({}); scan started", root["id"], root["path"]);
        }
        ("roots", Some("remove"), Some(id)) => {
            client.request(methods::ROOTS_REMOVE, json!({ "root_id": parse_i64(id)? }))?;
            println!("removed root {id}");
        }
        ("roots", Some("pause"), Some(id)) => {
            client.request(
                methods::ROOTS_UPDATE,
                json!({ "root_id": parse_i64(id)?, "paused": true }),
            )?;
            println!("paused root {id}");
        }
        ("roots", Some("resume"), Some(id)) => {
            client.request(
                methods::ROOTS_UPDATE,
                json!({ "root_id": parse_i64(id)?, "paused": false }),
            )?;
            println!("resumed root {id}");
        }
        ("scan", Some(id), _) => {
            client.request(methods::CATALOG_RESCAN, json!({ "root_id": parse_i64(id)? }))?;
            println!("rescan started for root {id}");
        }
        ("query", Some(id), state) => {
            let mut params = json!({ "root_id": parse_i64(id)? });
            if let Some(state) = state {
                params["state"] = json!(state);
            }
            pretty(&client.request(methods::CATALOG_QUERY, params)?);
        }
        ("compress", Some(id), _) => start_job(
            &mut client,
            json!({ "op": "compress", "root_id": parse_i64(id)? }),
            wait,
        )?,
        ("decompress", Some(id), _) => start_job(
            &mut client,
            json!({ "op": "decompress", "root_id": parse_i64(id)? }),
            wait,
        )?,
        ("migrate", Some(id), _) => start_job(
            &mut client,
            json!({ "op": "migrate", "root_id": parse_i64(id)? }),
            wait,
        )?,
        ("history", root_id, _) => {
            let mut params = json!({ "limit": 50 });
            if let Some(id) = root_id {
                params["root_id"] = json!(parse_i64(id)?);
            }
            pretty(&client.request(methods::HISTORY_RUNS, params)?);
        }
        ("audit", run_or_action, action) => {
            let mut params = json!({ "limit": 100 });
            match run_or_action {
                Some(s) if s.parse::<i64>().is_ok() => {
                    params["run_id"] = json!(parse_i64(s)?);
                    if let Some(action) = action {
                        params["action"] = json!(action);
                    }
                }
                Some(s) => params["action"] = json!(s),
                None => {}
            }
            pretty(&client.request(methods::AUDIT_LIST, params)?);
        }
        ("rules", Some(id), _) => {
            pretty(&client.request(methods::RULES_LIST, json!({ "root_id": parse_i64(id)? }))?);
        }
        ("measure", Some(mount), _) => start_job(
            &mut client,
            json!({ "op": "measure", "mount_point": mount }),
            wait,
        )?,
        ("volumes", None, _) => pretty(&client.request(methods::VOLUMES_LIST, Value::Null)?),
        ("jobs", None, _) => pretty(&client.request(methods::JOBS_LIST, Value::Null)?),
        ("pause", Some(id), _) => {
            client.request(methods::JOBS_PAUSE, json!({ "job_id": parse_u64(id)? }))?;
            println!("pause requested for job {id}");
        }
        ("resume", Some(id), _) => {
            client.request(methods::JOBS_RESUME, json!({ "job_id": parse_u64(id)? }))?;
            println!("resume requested for job {id}");
        }
        ("cancel", Some(id), _) => {
            client.request(methods::JOBS_CANCEL, json!({ "job_id": parse_u64(id)? }))?;
            println!("cancel requested for job {id}");
        }
        ("watch", None, _) => client.stream_events(None)?,
        _ => {
            println!("{USAGE}");
            return Err(format!("unrecognized command: {}", args.join(" ")));
        }
    }
    Ok(())
}

fn parse_i64(s: &str) -> Result<i64, String> {
    s.parse().map_err(|_| format!("not a number: {s}"))
}

fn parse_u64(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("not a number: {s}"))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("cider: {message}");
            ExitCode::FAILURE
        }
    }
}
