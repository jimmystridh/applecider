use cider_engine::scheduler::SystemGates;
use cider_engine::Engine;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(tracing::level_filters::LevelFilter::INFO.into())
                .from_env_lossy(),
        )
        .with_writer(std::io::stderr)
        .init();

    let socket_path = std::env::var_os("CIDER_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(cider_ipc::default_socket_path);
    let catalog_path = std::env::var_os("CIDER_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| cider_ipc::support_dir().join("catalog.db"));

    let engine = match Engine::start(&catalog_path) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("ciderd: cannot open catalog at {}: {e}", catalog_path.display());
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Err(e) = engine.enable_watching() {
        tracing::warn!("file watching unavailable, sweeps will full-scan: {e}");
    }
    engine.start_scheduler(Arc::new(SystemGates), Duration::from_secs(60));

    match ciderd::server::run(&socket_path, engine) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ciderd: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
