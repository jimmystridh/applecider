use cider_engine::{Engine, EngineError};
use cider_ipc::{
    error_codes, methods, AuditListParams, CatalogQueryParams, HistoryParams, JobIdParams, JobOp,
    JobTrigger, JobsStartParams, Notification, Request, Response, RootIdParams, RootsAddParams,
    RootsUpdateParams, RpcError, RulesSetParams, RunIdParams, VolumesMeasureParams,
};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::{fs, io, thread};

type SharedWriter = Arc<Mutex<UnixStream>>;

/// Events written to a client in one go while a job emits them in bursts.
const EVENT_BATCH: usize = 256;

/// Bind the socket and serve forever. Fails fast if another agent is live.
pub fn run(socket_path: &Path, engine: Arc<Engine>) -> io::Result<()> {
    let listener = bind(socket_path)?;
    tracing::info!("listening on {}", socket_path.display());
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let engine = Arc::clone(&engine);
                thread::spawn(move || {
                    if let Err(e) = handle_client(&engine, stream) {
                        tracing::debug!("client ended: {e}");
                    }
                });
            }
            Err(e) => tracing::warn!("accept failed: {e}"),
        }
    }
    Ok(())
}

/// Bind, refusing to displace a live agent and cleaning up stale sockets.
pub fn bind(socket_path: &Path) -> io::Result<UnixListener> {
    if socket_path.exists() {
        if UnixStream::connect(socket_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another agent is already running on this socket",
            ));
        }
        fs::remove_file(socket_path)?;
    }
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn handle_client(engine: &Arc<Engine>, stream: UnixStream) -> io::Result<()> {
    let writer: SharedWriter = Arc::new(Mutex::new(stream.try_clone()?));
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(e) => {
                write_json(
                    &writer,
                    &Response::err(0, error_codes::PARSE_ERROR, format!("bad request: {e}")),
                )?;
                continue;
            }
        };
        let id = request.id;
        let response = match dispatch(engine, &request.method, request.params, &writer) {
            Ok(result) => Response::ok(id, result),
            Err(error) => Response {
                jsonrpc: "2.0".to_owned(),
                id,
                result: None,
                error: Some(error),
            },
        };
        write_json(&writer, &response)?;
    }
    Ok(())
}

fn dispatch(
    engine: &Arc<Engine>,
    method: &str,
    params: Value,
    writer: &SharedWriter,
) -> Result<Value, RpcError> {
    match method {
        methods::HELLO => to_ok(engine.hello()),
        methods::SYSTEM_STATUS => to_ok(engine.system_status()),
        methods::ROOTS_LIST => to_ok(engine.roots_list().map_err(app_err)?),
        methods::ROOTS_ADD => {
            let p: RootsAddParams = parse(params)?;
            to_ok(engine.root_add(&p.path, p.settings).map_err(app_err)?)
        }
        methods::ROOTS_UPDATE => {
            let p: RootsUpdateParams = parse(params)?;
            to_ok(
                engine
                    .root_update(p.root_id, p.settings, p.paused)
                    .map_err(app_err)?,
            )
        }
        methods::ROOTS_REMOVE => {
            let p: RootIdParams = parse(params)?;
            engine.root_remove(p.root_id).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::RULES_SET => {
            let p: RulesSetParams = parse(params)?;
            engine.rules_set(p.root_id, &p.rules).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::RULES_LIST => {
            let p: RootIdParams = parse(params)?;
            to_ok(engine.rules_list(p.root_id).map_err(app_err)?)
        }
        methods::HISTORY_RUNS => {
            let p: HistoryParams = parse(params)?;
            to_ok(engine.history_runs(p.root_id, p.limit).map_err(app_err)?)
        }
        methods::HISTORY_SNAPSHOTS => {
            let p: HistoryParams = parse(params)?;
            to_ok(engine.history_snapshots(p.root_id, p.limit).map_err(app_err)?)
        }
        methods::HISTORY_ERRORS => {
            let p: RunIdParams = parse(params)?;
            to_ok(engine.history_errors(p.run_id).map_err(app_err)?)
        }
        methods::AUDIT_LIST => {
            let p: AuditListParams = parse(params)?;
            to_ok(
                engine
                    .audit_list(p.run_id, p.action.as_deref(), p.limit)
                    .map_err(app_err)?,
            )
        }
        methods::CATALOG_QUERY => {
            let p: CatalogQueryParams = parse(params)?;
            to_ok(engine.catalog_query(&p).map_err(app_err)?)
        }
        methods::CATALOG_RESCAN => {
            let p: RootIdParams = parse(params)?;
            engine.rescan(p.root_id).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::VOLUMES_LIST => to_ok(engine.volumes_list()),
        methods::VOLUMES_MEASURE => {
            let p: VolumesMeasureParams = parse(params)?;
            to_ok(
                engine
                    .job_start(
                        JobOp::Measure,
                        None,
                        Some(p.mount_point),
                        JobTrigger::Manual,
                    )
                    .map_err(app_err)?,
            )
        }
        methods::JOBS_START => {
            let p: JobsStartParams = parse(params)?;
            to_ok(
                engine
                    .job_start(p.op, p.root_id, p.mount_point, JobTrigger::Manual)
                    .map_err(app_err)?,
            )
        }
        methods::JOBS_PAUSE => {
            let p: JobIdParams = parse(params)?;
            engine.job_pause(p.job_id).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::JOBS_RESUME => {
            let p: JobIdParams = parse(params)?;
            engine.job_resume(p.job_id).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::JOBS_CANCEL => {
            let p: JobIdParams = parse(params)?;
            engine.job_cancel(p.job_id).map_err(app_err)?;
            Ok(Value::Null)
        }
        methods::JOBS_LIST => to_ok(engine.jobs_list()),
        methods::EVENTS_SUBSCRIBE => {
            let events = engine.subscribe();
            let writer = Arc::clone(writer);
            thread::spawn(move || {
                while let Ok(first) = events.recv() {
                    let mut lines = Vec::new();
                    for event in std::iter::once(first).chain(events.try_iter().take(EVENT_BATCH)) {
                        if let Err(e) = push_line(&mut lines, &Notification::event(&event)) {
                            tracing::warn!("dropped an event that failed to serialize: {e}");
                        }
                    }
                    if writer.lock().unwrap().write_all(&lines).is_err() {
                        break; // client gone; dropping the receiver unsubscribes
                    }
                }
            });
            Ok(Value::Bool(true))
        }
        other => Err(RpcError {
            code: error_codes::METHOD_NOT_FOUND,
            message: format!("unknown method: {other}"),
        }),
    }
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError {
        code: error_codes::INVALID_PARAMS,
        message: format!("invalid params: {e}"),
    })
}

fn to_ok<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| RpcError {
        code: error_codes::INTERNAL,
        message: format!("serialize failed: {e}"),
    })
}

fn app_err(e: EngineError) -> RpcError {
    let code = match e {
        EngineError::Invalid(_) => error_codes::APP,
        _ => error_codes::INTERNAL,
    };
    RpcError {
        code,
        message: e.to_string(),
    }
}

fn write_json<T: serde::Serialize>(writer: &SharedWriter, value: &T) -> io::Result<()> {
    let mut line = Vec::new();
    push_line(&mut line, value)?;
    writer.lock().unwrap().write_all(&line)
}

fn push_line<T: serde::Serialize>(lines: &mut Vec<u8>, value: &T) -> io::Result<()> {
    let start = lines.len();
    if let Err(e) = serde_json::to_writer(&mut *lines, value) {
        lines.truncate(start);
        return Err(e.into());
    }
    lines.push(b'\n');
    Ok(())
}
