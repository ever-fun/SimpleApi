//! Request handling: routing, authentication, and the ordered-fallback proxy
//! loop for `/v1/chat/completions`.

use std::sync::Arc;
use std::time::Instant;

use crate::classify::{self, Failure};
use crate::config::{Config, CooldownScope, RouteEntry};
use crate::cooldown::Cooldown;
use crate::jsonutil;
use crate::log;
use crate::server::{Conn, Method, ReadError, Request};
use crate::ui;
use crate::upstream;

/// Shared state for all connections.
pub struct AppState {
    config: std::sync::RwLock<Arc<Config>>,
    pub cooldown: Cooldown,
    pub stats: crate::stats::Stats,
    /// Where the setup UI saves changes (and where reloads read from).
    config_path: std::path::PathBuf,
    /// Parse/load error from startup, surfaced by the setup UI until fixed.
    config_error: std::sync::RwLock<Option<String>>,
}

impl AppState {
    pub fn new(
        config: Config,
        config_path: std::path::PathBuf,
        config_error: Option<String>,
    ) -> AppState {
        AppState {
            config: std::sync::RwLock::new(Arc::new(config)),
            cooldown: Cooldown::new(),
            stats: crate::stats::Stats::new(),
            config_path,
            config_error: std::sync::RwLock::new(config_error),
        }
    }

    /// The current configuration (cheap `Arc` clone; refreshes after a
    /// successful setup-UI save).
    pub fn config(&self) -> Arc<Config> {
        Arc::clone(&*self.config.read().expect("config lock"))
    }

    pub fn config_path(&self) -> &std::path::Path {
        &self.config_path
    }

    pub fn config_error(&self) -> Option<String> {
        self.config_error.read().expect("config_error lock").clone()
    }

    /// Re-read the config file from disk (called after the setup UI writes
    /// it) so changes apply without restarting the gateway. Uses the lenient
    /// parse: a config with providers but no models yet (or vice versa) is a
    /// valid mid-setup state.
    pub fn reload_config(&self) -> Result<(), String> {
        let src = std::fs::read_to_string(&self.config_path)
            .map_err(|e| format!("cannot read {}: {e}", self.config_path.display()))?;
        match Config::parse_partial(&src) {
            Ok(c) => {
                *self.config.write().expect("config lock") = Arc::new(c);
                *self.config_error.write().expect("config_error lock") = None;
                Ok(())
            }
            Err(e) => {
                *self.config_error.write().expect("config_error lock") = Some(e.0.clone());
                Err(e.0)
            }
        }
    }
}

const CHAT_SUFFIX: &str = "/chat/completions";

/// Which cooldown key an entry maps to. With `cooldown_scope = "provider"`
/// every model of a provider shares one key, so a daily limit on any of them
/// skips the whole provider.
fn cooldown_key<'a>(scope: CooldownScope, provider: &'a str, model: &'a str) -> (&'a str, &'a str) {
    match scope {
        CooldownScope::Provider => (provider, "*"),
        CooldownScope::Model => (provider, model),
    }
}

pub fn handle_conn(mut conn: Conn, state: Arc<AppState>) {
    let cfg = state.config();
    let max_body = cfg.server.max_body_mb.saturating_mul(1024 * 1024);
    // Idle keep-alive connections are reaped after 10 minutes.
    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(600)));

    loop {
        let req = match conn.read_request(max_body) {
            Ok(Some(r)) => r,
            Ok(None) => break, // peer closed cleanly
            Err(ReadError::Closed) => break,
            Err(ReadError::PayloadTooLarge(_limit)) => {
                let body = br#"{"error":{"message":"Request body too large","type":"invalid_request_error","code":"payload_too_large"}}"#;
                let _ = conn.write_response(
                    413,
                    "Payload Too Large",
                    &[("Content-Type".into(), "application/json".into())],
                    body,
                    false,
                );
                break;
            }
            Err(ReadError::BadRequest(msg)) => {
                let body = format!(
                    r#"{{"error":{{"message":{},"type":"invalid_request_error","code":"bad_request"}}}}"#,
                    jsonutil::escape_json(&msg)
                );
                let _ = conn.write_response(
                    400,
                    "Bad Request",
                    &[("Content-Type".into(), "application/json".into())],
                    body.as_bytes(),
                    false,
                );
                break;
            }
            Err(ReadError::Io(_)) => break,
        };

        let keep_alive = req.keep_alive
            && conn.requests_served < conn.max_requests
            && !req.header("connection").map(|v| v.eq_ignore_ascii_case("close")).unwrap_or(false);

        if let Err(e) = dispatch(&mut conn, &req, &state, keep_alive) {
            log::warn(&format!("connection error while responding: {e}"));
            break;
        }

        if !keep_alive {
            break;
        }
    }
    conn.close();
}

fn dispatch(
    conn: &mut Conn,
    req: &Request,
    state: &AppState,
    keep_alive: bool,
) -> std::io::Result<()> {
    let path = req.path.as_str();

    // Normalize an optional `/v1` prefix so both `/v1/...` and `/...` work.
    let normalized = path.strip_prefix("/v1").unwrap_or(path);
    let normalized = if normalized.is_empty() { "/" } else { normalized };

    match (req.method, normalized) {
        (Method::Get, "/health") => {
            conn.write_response(
                200,
                "OK",
                &[("Content-Type".into(), "application/json".into())],
                br#"{"status":"ok","service":"simpleapi"}"#,
                keep_alive,
            )
        }
        (Method::Get, "/models") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            list_models(conn, state, keep_alive)
        }
        (Method::Post, "/chat/completions") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            chat_completions(conn, req, state, keep_alive)
        }
        // Built-in setup UI (form page + JSON API that writes config.toml
        // and hot-reloads this gateway).
        (Method::Get, "/") | (Method::Get, "/setup") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            conn.write_response(
                200,
                "OK",
                &[("Content-Type".into(), "text/html; charset=utf-8".into())],
                ui::page().as_bytes(),
                keep_alive,
            )
        }
        (Method::Get, "/api/setup/state") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            let body = ui::state_json(state);
            conn.write_response(
                200,
                "OK",
                &[("Content-Type".into(), "application/json".into())],
                body.as_bytes(),
                keep_alive,
            )
        }
        (Method::Post, "/api/setup/provider") | (Method::Post, "/api/setup/model") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            if !same_origin(req) {
                conn.write_response(
                    403,
                    "Forbidden",
                    &[("Content-Type".into(), "application/json".into())],
                    br#"{"ok":false,"error":"cross-origin request rejected"}"#,
                    keep_alive,
                )?;
                return Ok(());
            }
            let (status, body) = if normalized == "/api/setup/provider" {
                ui::add_provider(state, &req.body)
            } else {
                ui::add_model(state, &req.body)
            };
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                _ => "Internal Server Error",
            };
            conn.write_response(
                status,
                reason,
                &[("Content-Type".into(), "application/json".into())],
                body.as_bytes(),
                keep_alive,
            )
        }
        // Observability: per-provider attempts/errors/latency + cooldowns.
        (Method::Get, "/stats") => {
            if !authorized(req, state)? {
                return unauthorized(conn, keep_alive);
            }
            let mut cds = std::collections::BTreeMap::new();
            for (p, _m, secs) in state.cooldown.snapshot() {
                let e = cds.entry(p).or_insert(0u64);
                *e = (*e).max(secs);
            }
            let body = state.stats.snapshot_json(&cds);
            conn.write_response(
                200,
                "OK",
                &[("Content-Type".into(), "application/json".into())],
                body.as_bytes(),
                keep_alive,
            )
        }
        (Method::Get | Method::Post, _) | (Method::Other, _) => {
            let body = format!(
                r#"{{"error":{{"message":{},"type":"invalid_request_error","code":"unknown_endpoint"}}}}"#,
                jsonutil::escape_json(&format!(
                    "Unknown endpoint {} {}. Supported: POST /v1/chat/completions, GET /v1/models, GET /health",
                    req.method_str(),
                    path
                ))
            );
            let status = if matches!(req.method, Method::Get | Method::Post) {
                404
            } else {
                405
            };
            let reason = if status == 404 { "Not Found" } else { "Method Not Allowed" };
            conn.write_response(
                status,
                reason,
                &[("Content-Type".into(), "application/json".into())],
                body.as_bytes(),
                keep_alive,
            )
        }
    }
}

impl Request {
    fn method_str(&self) -> &'static str {
        match self.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Other => "OTHER",
        }
    }
}

/// Optional gateway-level bearer auth (`server.gateway_api_key_env`).
fn authorized(req: &Request, state: &AppState) -> std::io::Result<bool> {
    let cfg = state.config();
    let Some(env_name) = cfg.server.gateway_api_key_env.as_ref() else {
        return Ok(true);
    };
    let expected = match std::env::var(env_name) {
        Ok(v) if !v.is_empty() => v,
        _ => {
            // Misconfigured gateway key: fail closed with a clear log line.
            log::error(&format!(
                "server.gateway_api_key_env = {env_name} but the variable is not set — rejecting requests"
            ));
            return Ok(false);
        }
    };
    let presented = req
        .header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .or_else(|| req.header("authorization"));
    Ok(presented == Some(expected.as_str()))
}

/// Browser same-origin check for the setup API (CSRF guard). Requests
/// without an `Origin` header (curl, tests) are allowed; browsers always
/// send one on cross-origin and same-origin POSTs alike.
fn same_origin(req: &Request) -> bool {
    let (Some(origin), Some(host)) = (req.header("origin"), req.header("host")) else {
        return true;
    };
    let origin_host = origin
        .trim_end_matches('/')
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    fn strip_port(h: &str) -> &str {
        // Strip only explicit default ports so :8080-style differences remain.
        h.strip_suffix(":443").or_else(|| h.strip_suffix(":80")).unwrap_or(h)
    }
    origin_host == host || strip_port(origin_host) == strip_port(host)
}

fn unauthorized(conn: &mut Conn, keep_alive: bool) -> std::io::Result<()> {
    conn.write_response(
        401,
        "Unauthorized",
        &[
            ("Content-Type".into(), "application/json".into()),
            ("WWW-Authenticate".into(), "Bearer".into()),
        ],
        br#"{"error":{"message":"Missing or invalid API key","type":"invalid_request_error","code":"invalid_api_key"}}"#,
        keep_alive,
    )
}

fn list_models(conn: &mut Conn, state: &AppState, keep_alive: bool) -> std::io::Result<()> {
    let mut data = String::from("[");
    let mut first = true;
    let cfg = state.config();
    for alias in cfg.models.keys() {
        if !first {
            data.push(',');
        }
        first = false;
        data.push_str(&format!(
            r#"{{"id":{},"object":"model","created":0,"owned_by":"simpleapi"}}"#,
            jsonutil::escape_json(alias)
        ));
    }
    data.push(']');
    let body = format!(r#"{{"object":"list","data":{data}}}"#);
    conn.write_response(
        200,
        "OK",
        &[("Content-Type".into(), "application/json".into())],
        body.as_bytes(),
        keep_alive,
    )
}

/// Correlation ID for one chat request: returned as `X-Request-Id`, sent
/// upstream, and prefixed to every log line of the request (traceability
/// pattern borrowed from OmniRoute).
fn new_request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{nanos:x}-{:x}", N.fetch_add(1, Ordering::Relaxed))
}

/// The heart of the gateway: resolve the alias, then walk the fallback list
/// until one upstream succeeds.
fn chat_completions(
    conn: &mut Conn,
    req: &Request,
    state: &AppState,
    keep_alive: bool,
) -> std::io::Result<()> {
    let body = &req.body;
    let rid = new_request_id();
    state.stats.record_request();

    if !jsonutil::looks_like_json_object(body) {
        return error_response(
            conn,
            keep_alive,
            400,
            "invalid_request_error",
            "bad_request",
            "Request body must be a JSON object",
            &rid,
        );
    }
    let Some(alias) = jsonutil::top_level_string(body, "model") else {
        return error_response(
            conn,
            keep_alive,
            400,
            "invalid_request_error",
            "missing_model",
            "Request body is missing the top-level `model` field",
            &rid,
        );
    };
    let stream = jsonutil::top_level_bool(body, "stream").unwrap_or(false);

    let cfg = state.config();
    let Some(entries) = cfg.models.get(&alias) else {
        return error_response(
            conn,
            keep_alive,
            404,
            "invalid_request_error",
            "model_not_found",
            &format!(
                "The model '{alias}' is not configured. Configured models: {}",
                cfg
                    .models
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            &rid,
        );
    };

    // Skip pairs that are cooling down — unless everything is, in which case
    // we try anyway (cooldowns are heuristics; availability wins).
    let active: Vec<&RouteEntry> = entries
        .iter()
        .filter(|e| {
            let (cp, cm) = cooldown_key(cfg.server.cooldown_scope, &e.provider, &e.model);
            !state.cooldown.is_cooling(cp, cm)
        })
        .collect();
    let active: Vec<&RouteEntry> = if active.is_empty() {
        entries.iter().collect()
    } else {
        active
    };

    // OpenAI reasoning-style `role: "developer"` messages are rewritten to
    // `system` for cross-provider compatibility (pattern from OmniRoute).
    let base_body = jsonutil::normalize_developer_roles(body);

    let started = Instant::now();
    let mut attempts: Vec<String> = Vec::new();
    let mut any_attempt = false;

    for (idx, entry) in active.iter().enumerate() {
        any_attempt = true;
        let provider = &cfg.providers[&entry.provider];
        let label = entry.to_string();

        // API key: env var first (when set), else the inline `api_key` from
        // config.toml — resolved at request time.
        let api_key = match provider.resolved_key() {
            Some(k) => k,
            None => {
                let msg = if provider.api_key_env.is_empty() {
                    format!("no API key configured for provider {}", entry.provider)
                } else if provider.api_key.is_some() {
                    format!(
                        "no API key for provider {}: inline api_key is empty and {} is not set",
                        entry.provider, provider.api_key_env
                    )
                } else {
                    format!(
                        "environment variable {} (provider {}) is not set",
                        provider.api_key_env, entry.provider
                    )
                };
                log::warn(&format!(
                    "[{rid}] attempt {}/{} skipped ({label}): {msg}",
                    idx + 1,
                    active.len()
                ));
                state.stats.record_attempt(&entry.provider, false, "no key", 0);
                attempts.push(format!("{label}: {msg}"));
                continue;
            }
        };

        // Rewrite the model field to the upstream model name for this attempt.
        let upstream_body = if entry.model != alias {
            jsonutil::replace_top_level_string(&base_body, "model", &entry.model)
        } else {
            base_body.clone()
        };

        let url = upstream::join_url(&provider.base_url, CHAT_SUFFIX);
        let mut headers = Vec::new();
        headers.push(format!(
            "{}: {}{}",
            provider.api_key_header,
            provider.api_key_prefix,
            sanitize_header_value(&api_key)
        ));
        for (k, v) in &provider.headers {
            headers.push(format!(
                "{}: {}",
                sanitize_header_value(k),
                sanitize_header_value(v)
            ));
        }

        headers.push(format!("X-Request-Id: {rid}"));

        let attempt_started = Instant::now();
        let resp = match upstream::call(&url, &headers, &upstream_body, cfg.server.upstream_timeout_secs)
        {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("connection failure ({e})");
                state
                    .stats
                    .record_attempt(&entry.provider, false, "connection failure", attempt_started.elapsed().as_millis());
                log::warn(&format!(
                    "[{rid}] attempt {}/{} failed for {label}: {msg}",
                    idx + 1,
                    active.len()
                ));
                attempts.push(format!("{label}: {msg}"));
                continue;
            }
        };

        let status = resp.status;
        if (200..300).contains(&status) {
            let via = format!(
                "{label} (attempt {}, {}ms)",
                idx + 1,
                attempt_started.elapsed().as_millis()
            );
            if stream {
                state
                    .stats
                    .record_attempt(&entry.provider, true, "", attempt_started.elapsed().as_millis());
                // Once upstream headers say 200 we are committed: streaming
                // fallback only happens before any bytes are forwarded.
                return forward_stream(conn, resp, keep_alive, &via, &rid);
            }
            // Non-stream: buffer first so a truncated transfer can still fall
            // back to the next provider.
            let content_type = resp
                .header("content-type")
                .unwrap_or("application/json")
                .to_string();
            let cache_control = resp.header("cache-control").map(|s| s.to_string());
            let limit = max_response_bytes(state);
            match resp.read_body(limit) {
                Ok((up_body, 0)) => {
                    state
                        .stats
                        .record_attempt(&entry.provider, true, "", attempt_started.elapsed().as_millis());
                    log::info(&format!(
                        "[{rid}] forwarded {} bytes to client via {via}",
                        up_body.len()
                    ));
                    let mut extra = vec![("Content-Type".to_string(), content_type)];
                    if let Some(cc) = cache_control {
                        extra.push(("Cache-Control".to_string(), cc));
                    }
                    extra.push(("X-Request-Id".to_string(), rid.to_string()));
                    extra.push((
                        "X-SimpleApi-Via".to_string(),
                        sanitize_header_value(&via),
                    ));
                    return conn.write_response(200, "OK", &extra, &up_body, keep_alive);
                }
                Ok((_, exit)) => {
                    let msg = format!(
                        "upstream body truncated (curl exit {exit}) after status {status}"
                    );
                    state
                        .stats
                        .record_attempt(&entry.provider, false, "truncated response", attempt_started.elapsed().as_millis());
                    log::warn(&format!(
                        "[{rid}] attempt {}/{} failed for {label}: {msg}",
                        idx + 1,
                        active.len()
                    ));
                    attempts.push(format!("{label}: {msg}"));
                    continue;
                }
                Err(upstream::ReadBodyError::TooLarge(_)) => {
                    let msg = format!("upstream response exceeds size limit ({limit} bytes)");
                    state
                        .stats
                        .record_attempt(&entry.provider, false, "response too large", attempt_started.elapsed().as_millis());
                    log::warn(&format!(
                        "[{rid}] attempt {}/{} failed for {label}: {msg}",
                        idx + 1,
                        active.len()
                    ));
                    attempts.push(format!("{label}: {msg}"));
                    continue;
                }
                Err(upstream::ReadBodyError::Io(e)) => {
                    let msg = format!("failed reading upstream response: {e}");
                        state
                            .stats
                            .record_attempt(&entry.provider, false, "read error", attempt_started.elapsed().as_millis());
                    attempts.push(format!("{label}: {msg}"));
                    continue;
                }
            }
        }

        // Failure: buffer the error body so we can classify it (and forward
        // request-shaped errors verbatim).
        let err_limit = 1024 * 1024;
        let (err_body, curl_exit) = match resp.read_body(err_limit) {
            Ok(x) => x,
            Err(upstream::ReadBodyError::TooLarge(_)) => {
                let msg = "upstream error response too large".to_string();
                state
                    .stats
                    .record_attempt(&entry.provider, false, "error response too large", attempt_started.elapsed().as_millis());
                attempts.push(format!("{label}: {msg}"));
                continue;
            }
            Err(upstream::ReadBodyError::Io(e)) => {
                let msg = format!("failed reading upstream response: {e}");
                    state
                        .stats
                        .record_attempt(&entry.provider, false, "read error", attempt_started.elapsed().as_millis());
                attempts.push(format!("{label}: {msg}"));
                continue;
            }
        };

        // A nonzero curl exit after headers means the transfer broke — treat
        // it as a connection failure even though we have a status code.
        let failure = if curl_exit != 0 {
            Failure::Connection
        } else {
            classify::classify_with(0, status, &err_body, &cfg.server.quota_patterns)
                .unwrap_or(Failure::ServerError)
        };

        match failure {
            Failure::Quota => {
                let cd = cfg.server.cooldown_secs;
                let (cp, cm) = cooldown_key(cfg.server.cooldown_scope, &entry.provider, &entry.model);
                state.cooldown.penalize(cp, cm, cd);
                let msg = format!(
                    "quota-like error (HTTP {status}, cooling down for {cd}s)"
                );
                state
                    .stats
                    .record_attempt(&entry.provider, false, "quota exceeded", attempt_started.elapsed().as_millis());
                log::warn(&format!(
                    "[{rid}] attempt {}/{} failed for {label}: {msg}",
                    idx + 1,
                    active.len()
                ));
                attempts.push(format!("{label}: {msg}"));
            }
            Failure::BadRequest => {
                // Request-shaped: return the upstream error to the client
                // verbatim (status + body), no fallback.
                log::warn(&format!(
                    "[{rid}] upstream {label} rejected the request (HTTP {status}); returning error to client"
                ));
                state
                    .stats
                    .record_attempt(&entry.provider, false, "bad request", attempt_started.elapsed().as_millis());
                let mut headers_out = upstream_error_headers(&err_body);
                headers_out.push(("X-Request-Id".to_string(), rid.to_string()));
                return conn.write_response(
                    status,
                    reason_for(status),
                    &headers_out,
                    &err_body,
                    keep_alive,
                );
            }
            other => {
                let msg = format!("{} (HTTP {status})", other.label());
                state
                    .stats
                    .record_attempt(&entry.provider, false, other.label(), attempt_started.elapsed().as_millis());
                log::warn(&format!(
                    "[{rid}] attempt {}/{} failed for {label}: {msg}",
                    idx + 1,
                    active.len()
                ));
                attempts.push(format!("{label}: {msg}"));
            }
        }
    }

    if !any_attempt {
        // Unreachable in practice (entries is non-empty).
        return error_response(
            conn,
            keep_alive,
            500,
            "server_error",
            "internal_error",
            "No upstream attempts available",
            &rid,
        );
    }

    // Everything failed: aggregate into an OpenAI-style error object.
    let detail = attempts.join("; ");
    let quota_only = !attempts.is_empty()
        && attempts.iter().all(|a| a.contains("quota-like error"));
    let (status, reason, code) = if quota_only {
        (503, "Service Unavailable", "upstream_quota_exceeded")
    } else {
        (502, "Bad Gateway", "upstream_unavailable")
    };
    let message = format!(
        "All upstream attempts failed for model '{alias}': {detail}"
    );
    log::error(&format!(
        "[{rid}] giving up on '{alias}' after {} attempt(s) in {}ms",
        attempts.len(),
        started.elapsed().as_millis()
    ));

    let mut extra = vec![("Content-Type".to_string(), "application/json".to_string())];
    extra.push(("X-Request-Id".to_string(), rid.to_string()));
    if quota_only {
        // Best-effort Retry-After: the longest remaining cooldown among entries.
        let retry = entries
            .iter()
            .map(|e| {
                let (cp, cm) = cooldown_key(cfg.server.cooldown_scope, &e.provider, &e.model);
                state.cooldown.remaining_secs(cp, cm)
            })
            .max()
            .unwrap_or(0);
        if retry > 0 {
            extra.push(("Retry-After".to_string(), retry.to_string()));
        }
    }
    let body = format!(
        r#"{{"error":{{"message":{},"type":"api_error","code":{}}}}}"#,
        jsonutil::escape_json(&message),
        jsonutil::escape_json(code)
    );
    conn.write_response(status, reason, &extra, body.as_bytes(), keep_alive)
}

fn max_response_bytes(state: &AppState) -> usize {
    state.config().server.max_body_mb.saturating_mul(1024 * 1024).max(1024 * 1024)
}

fn sanitize_header_value(v: &str) -> String {
    v.chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect()
}

fn reason_for(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Upstream Error",
    }
}

fn upstream_error_headers(body: &[u8]) -> Vec<(String, String)> {
    let ct = if jsonutil::looks_like_json_object(body) {
        "application/json"
    } else {
        "text/plain"
    };
    vec![("Content-Type".into(), ct.into())]
}

fn error_response(
    conn: &mut Conn,
    keep_alive: bool,
    status: u16,
    err_type: &str,
    code: &str,
    message: &str,
    rid: &str,
) -> std::io::Result<()> {
    let body = format!(
        r#"{{"error":{{"message":{},"type":{},"code":{}}}}}"#,
        jsonutil::escape_json(message),
        jsonutil::escape_json(err_type),
        jsonutil::escape_json(code)
    );
    let reason = reason_for(status);
    conn.write_response(
        status,
        reason,
        &[
            ("Content-Type".into(), "application/json".into()),
            ("X-Request-Id".into(), rid.to_string()),
        ],
        body.as_bytes(),
        keep_alive,
    )
}

/// Stream a successful upstream response to the client as chunked
/// `text/event-stream` (or whatever content type upstream chose).
fn forward_stream(
    conn: &mut Conn,
    resp: upstream::UpstreamResponse,
    keep_alive: bool,
    via: &str,
    rid: &str,
) -> std::io::Result<()> {
    let content_type = resp
        .header("content-type")
        .unwrap_or("text/event-stream")
        .to_string();
    let cache_control = resp.header("cache-control").map(|s| s.to_string());
    let mut extra = vec![("Content-Type".to_string(), content_type)];
    if let Some(cc) = cache_control {
        extra.push(("Cache-Control".to_string(), cc));
    }
    extra.push(("X-Request-Id".to_string(), rid.to_string()));
    extra.push(("X-SimpleApi-Via".to_string(), sanitize_header_value(via)));

    conn.write_stream_head(200, "OK", &extra, keep_alive)?;

    let mut stream = resp.into_stream();
    let mut buf = [0u8; 16 * 1024];
    let mut total: u64 = 0;
    let pump = loop {
        match std::io::Read::read(&mut stream, &mut buf) {
            Ok(0) => break Ok(total),
            Ok(n) => {
                total += n as u64;
                if let Err(e) = conn.write_chunk(&buf[..n]) {
                    break Err(e);
                }
            }
            Err(e) => break Err(e),
        }
    };
    let curl_exit = stream.finish();

    match pump {
        Ok(_) if curl_exit == 0 => {
            conn.finish_chunks()?;
            log::info(&format!(
                "[{rid}] streamed {total} bytes to client via {via}"
            ));
            Ok(())
        }
        Ok(_) => {
            // Upstream died mid-stream after we already sent a 200: drop the
            // connection without the terminating chunk so the client notices
            // the truncation instead of treating it as complete.
            log::warn(&format!(
                "[{rid}] upstream stream ended abnormally (curl exit {curl_exit}) after {total} bytes; \
                 aborting client stream via {via}"
            ));
            conn.abort_stream();
            Ok(())
        }
        Err(e) => {
            log::warn(&format!("[{rid}] client connection dropped mid-stream: {e}"));
            conn.abort_stream();
            Ok(())
        }
    }
}

