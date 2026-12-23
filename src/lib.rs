//! SimpleApi — a local, OpenAI-compatible API gateway.
//!
//! Clients speak the OpenAI `/v1/chat/completions` protocol; SimpleApi routes
//! each request through an ordered list of configured provider/model pairs,
//! automatically falling back on rate limits, daily-quota errors, server
//! errors, and connection failures, with cooldowns for quota exhaustion.

pub mod classify;
pub mod config;
pub mod cooldown;
pub mod handler;
pub mod jsonutil;
pub mod log;
pub mod server;
pub mod setup;
pub mod stats;
pub mod ui;
pub mod upstream;

use config::Config;
use handler::AppState;
use std::net::TcpListener;
use std::sync::Arc;

/// Run the accept loop on an already-bound listener with an in-memory config
/// (used by integration tests). Blocks forever.
pub fn serve(listener: TcpListener, config: Config) {
    serve_state(
        listener,
        AppState::new(config, std::path::PathBuf::from("config.toml"), None),
    );
}

/// Run the accept loop with a fully constructed state (config path included,
/// so the setup UI can save and hot-reload). Blocks forever.
pub fn serve_state(listener: TcpListener, state: AppState) {
    let state = Arc::new(state);

    let addr = listener.local_addr().expect("listener addr");
    log::info(&format!("listening on http://{addr}"));

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = state.clone();
                std::thread::spawn(move || {
                    let max_requests = 1000;
                    match server::Conn::new(stream, max_requests) {
                        Ok(conn) => handler::handle_conn(conn, state),
                        Err(e) => log::warn(&format!("failed to accept connection: {e}")),
                    }
                });
            }
            Err(e) => {
                log::warn(&format!("accept error: {e}"));
            }
        }
    }
}

/// Bind `config.server.bind` and serve. Returns only on a bind error.
pub fn bind_and_serve(config: Config) -> std::io::Result<()> {
    bind_and_serve_from(config, std::path::PathBuf::from("config.toml"), None)
}

/// Like [`bind_and_serve`], but remembers where the config lives (for the
/// setup UI's save-and-reload) and any load error to surface in the UI.
pub fn bind_and_serve_from(
    config: Config,
    config_path: std::path::PathBuf,
    config_error: Option<String>,
) -> std::io::Result<()> {
    let listener = server::bind(&config.server.bind)?;
    serve_state(
        listener,
        AppState::new(config, config_path, config_error),
    );
    Ok(())
}
