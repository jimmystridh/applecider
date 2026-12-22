//! End-to-end smoke test (design §11 M0/M1 exit criteria): a real agent on a
//! real socket, driving real compression on real APFS, observed over the
//! same protocol the desktop app uses.

use cider_engine::Engine;
use cider_ipc::{
    methods, Event, JobState, Request, RootSettings, Schedule, ServerMessage,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, LineWriter, Write};
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use std::{fs, thread};

struct TestClient {
    reader: BufReader<UnixStream>,
    writer: LineWriter<UnixStream>,
    next_id: u64,
    pending_events: Vec<Event>,
}

impl TestClient {
    fn connect(path: &Path) -> Self {
        // The socket file exists slightly before the agent listens on it, so
        // wait for a connection rather than for the file.
        let stream = (0..100)
            .find_map(|_| {
                UnixStream::connect(path)
                    .inspect_err(|_| thread::sleep(Duration::from_millis(20)))
                    .ok()
            })
            .expect("connect to agent");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: LineWriter::new(stream),
            next_id: 1,
            pending_events: Vec::new(),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method, params);
        serde_json::to_writer(&mut self.writer, &request).unwrap();
        self.writer.write_all(b"\n").unwrap();

        loop {
            match self.read_message() {
                ServerMessage::Response(response) => {
                    assert_eq!(response.id, id);
                    assert!(
                        response.error.is_none(),
                        "{method} failed: {:?}",
                        response.error
                    );
                    return response.result.unwrap_or(Value::Null);
                }
                ServerMessage::Event(event) => self.pending_events.push(event),
            }
        }
    }

    fn read_message(&mut self) -> ServerMessage {
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("read from agent");
        assert!(!line.is_empty(), "agent closed the connection");
        ServerMessage::parse(&line).expect("valid server message")
    }

    fn wait_event(&mut self, mut pred: impl FnMut(&Event) -> bool) -> Event {
        if let Some(pos) = self.pending_events.iter().position(&mut pred) {
            return self.pending_events.remove(pos);
        }
        loop {
            match self.read_message() {
                ServerMessage::Event(event) => {
                    if pred(&event) {
                        return event;
                    }
                }
                ServerMessage::Response(r) => panic!("unexpected response: {r:?}"),
            }
        }
    }
}

#[test]
fn compress_root_over_the_wire() {
    // Short base dir: unix socket paths are limited to ~104 bytes.
    let base = tempfile::tempdir_in("/private/tmp").unwrap();
    let socket_path = base.path().join("agent.sock");

    // Data to manage — under $HOME, because /private (and thus $TMPDIR) is
    // correctly on the engine's deny list.
    let home = std::env::var("HOME").unwrap();
    let data_base = tempfile::Builder::new()
        .prefix(".cider-e2e-")
        .tempdir_in(home)
        .unwrap();
    let data = data_base.path().join("data");
    fs::create_dir_all(data.join("sub")).unwrap();
    let content = vec![b'z'; 128 * 1024];
    fs::write(data.join("sub/report.txt"), &content).unwrap();
    fs::write(data.join("notes.md"), &content).unwrap();
    fs::write(data.join("empty"), b"").unwrap();

    let engine = Engine::start_in_memory().unwrap();
    let server_socket = socket_path.clone();
    thread::spawn(move || {
        ciderd::server::run(&server_socket, engine).unwrap();
    });
    let mut client = TestClient::connect(&socket_path);

    // hello + subscribe
    let hello = client.request(methods::HELLO, Value::Null);
    assert_eq!(hello["protocol_version"], cider_ipc::PROTOCOL_VERSION);
    assert_eq!(client.request(methods::EVENTS_SUBSCRIBE, Value::Null), true);

    // add root (quiet window 0: the fixture was written just now)
    let settings = RootSettings {
        quiet_window_secs: 0,
        schedule: Schedule::Manual,
        ..Default::default()
    };
    let root = client.request(
        methods::ROOTS_ADD,
        json!({ "path": data.to_str().unwrap(), "settings": settings }),
    );
    let root_id = root["id"].as_i64().unwrap();

    // the add triggered a scan
    client.wait_event(|e| matches!(e, Event::ScanFinished { .. }));

    // start a compress job and wait for it to finish
    let job = client.request(
        methods::JOBS_START,
        json!({ "op": "compress", "root_id": root_id }),
    );
    let job_id = job["id"].as_u64().unwrap();
    let finished = client.wait_event(
        |e| matches!(e, Event::JobFinished { job_id: id, .. } if *id == job_id),
    );
    let Event::JobFinished { state, summary, .. } = finished else {
        unreachable!()
    };
    assert_eq!(state, JobState::Finished);
    assert_eq!(summary.files_compressed, 2, "summary: {summary:?}");
    assert_eq!(summary.error_count, 0);

    // the files really are transparently compressed, contents intact
    for rel in ["sub/report.txt", "notes.md"] {
        let path = data.join(rel);
        let meta = path.symlink_metadata().unwrap();
        assert_ne!(meta.st_flags() & libc::UF_COMPRESSED, 0, "{rel}");
        assert_eq!(fs::read(&path).unwrap(), content, "{rel}");
    }

    // catalog agrees over the wire
    let result = client.request(
        methods::CATALOG_QUERY,
        json!({ "root_id": root_id, "state": "compressed" }),
    );
    assert_eq!(result["entries"].as_array().unwrap().len(), 2);
    assert_eq!(result["stats"]["compressed_files"], 2);
    assert_eq!(result["stats"]["wont_files"], 1); // the empty file

    // volumes include the boot volume
    let volumes = client.request(methods::VOLUMES_LIST, Value::Null);
    assert!(volumes
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["mount_point"] == "/"));

    // decompress restores the originals
    let job = client.request(
        methods::JOBS_START,
        json!({ "op": "decompress", "root_id": root_id }),
    );
    let job_id = job["id"].as_u64().unwrap();
    client.wait_event(|e| matches!(e, Event::JobFinished { job_id: id, .. } if *id == job_id));
    for rel in ["sub/report.txt", "notes.md"] {
        let meta = data.join(rel).symlink_metadata().unwrap();
        assert_eq!(meta.st_flags() & libc::UF_COMPRESSED, 0, "{rel}");
    }
}

#[test]
fn double_bind_refused() {
    let base = tempfile::tempdir_in("/private/tmp").unwrap();
    let socket_path = base.path().join("agent.sock");
    let _listener = ciderd::server::bind(&socket_path).unwrap();
    // A live socket must not be displaced… but bind() only detects liveness
    // via connect, which needs an accept loop; a bound-but-unaccepted socket
    // still connects on macOS (backlog), so this asserts the refusal path.
    let err = ciderd::server::bind(&socket_path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
}
