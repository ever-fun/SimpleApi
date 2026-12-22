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
pub mod upstream;

use config::Config;
use handler::AppState;
use std::net::TcpListener;
use std::sync::Arc;

/// Run the accept loop on an already-bound listener (used by `main` and by
/// integration tests). Blocks forever.
pub fn serve(listener: TcpListener, config: Config) {
    let state = Arc::new(AppState {
        config: Arc::new(config),
        cooldown: cooldown::Cooldown::new(),
    });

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
    let listener = server::bind(&config.server.bind)?;
    serve(listener, config);
    Ok(())
}
