//! End-to-end tests: real gateway (in-process) + real curl + mock upstreams
//! over loopback TCP. These verify the fallback, cooldown, and streaming
//! behavior that unit tests cannot cover.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use simpleapi::config::Config;

// ---------------------------------------------------------------------------
// Mock upstream
// ---------------------------------------------------------------------------

struct Mock {
    pub addr: SocketAddr,
    pub hits: Arc<Mutex<Vec<Vec<u8>>>>,
    pub heads: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn hit_count(&self) -> usize {
        self.hits.lock().unwrap().len()
    }

    fn last_body(&self) -> Vec<u8> {
        let hits = self.hits.lock().unwrap();
        hits.last().cloned().unwrap_or_default()
    }

    fn last_head(&self) -> String {
        let heads = self.heads.lock().unwrap();
        heads.last().cloned().unwrap_or_default()
    }
}

enum Body {
    /// Fixed body with Content-Length.
    Fixed { status: u16, reason: &'static str, ctype: &'static str, body: String },
    /// Streamed parts with flush + delay between them (no Content-Length:
    /// framed by connection close, like a cut-short SSE stream).
    Stream {
        status: u16,
        reason: &'static str,
        ctype: &'static str,
        parts: Vec<String>,
        delay_ms: u64,
    },
}

fn start_mock(body: Body) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let addr = listener.local_addr().unwrap();
    let hits: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let heads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_c = hits.clone();
    let heads_c = heads.clone();

    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let hits = hits_c.clone();
            let heads = heads_c.clone();
            // Read request head.
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let head_end = buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|p| p + 4)
                .unwrap_or(buf.len());
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            heads.lock().unwrap().push(head.clone());
            let cl = head
                .lines()
                .find(|l| l.to_lowercase().starts_with("content-length:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let chunked = head
                .to_lowercase()
                .contains("transfer-encoding: chunked");
            let mut body_bytes = buf[head_end.min(buf.len())..].to_vec();
            if chunked {
                // Minimal chunked decode (curl emits single-byte chunks for
                // unknown sizes; tests only send small bodies).
                let mut decoded = Vec::new();
                loop {
                    let text = String::from_utf8_lossy(&body_bytes).to_string();
                    let Some(nl) = text.find("\r\n") else { break };
                    let size = usize::from_str_radix(text[..nl].trim(), 16).unwrap_or(0);
                    if size == 0 {
                        break;
                    }
                    let start = nl + 2;
                    if body_bytes.len() < start + size {
                        break;
                    }
                    decoded.extend_from_slice(&body_bytes[start..start + size]);
                    body_bytes = body_bytes[start + size..].to_vec();
                    if body_bytes.starts_with(b"\r\n") {
                        body_bytes = body_bytes[2..].to_vec();
                    }
                }
                body_bytes = decoded;
            } else {
                while body_bytes.len() < cl {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
                        Err(_) => break,
                    }
                }
                body_bytes.truncate(cl);
            }
            hits.lock().unwrap().push(body_bytes);

            match &body {
                Body::Fixed {
                    status,
                    reason,
                    ctype,
                    body,
                } => {
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Body::Stream {
                    status,
                    reason,
                    ctype,
                    parts,
                    delay_ms,
                } => {
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.flush();
                    for (i, p) in parts.iter().enumerate() {
                        if i > 0 {
                            thread::sleep(Duration::from_millis(*delay_ms));
                        }
                        let _ = stream.write_all(p.as_bytes());
                        let _ = stream.flush();
                    }
                }
            }
            // stream dropped -> connection closed
        }
    });

    Mock { addr, hits, heads }
}

// ---------------------------------------------------------------------------
// Gateway + client helpers
// ---------------------------------------------------------------------------

fn start_gateway(config_toml: &str) -> SocketAddr {
    // Keep curl (spawned per attempt) from honoring any ambient proxies.
    std::env::set_var("NO_PROXY", "*");
    std::env::set_var("no_proxy", "*");

    let config = Config::parse(config_toml).expect("config parses");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway");
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || simpleapi::serve(listener, config));
    addr
}

fn http_raw(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect gateway");
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn post_chat(addr: SocketAddr, body: &str) -> String {
    http_raw(
        addr,
        &format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        ),
    )
}

fn status_of(resp: &str) -> u16 {
    resp.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn body_of(resp: &str) -> &str {
    resp.split("\r\n\r\n").nth(1).unwrap_or("")
}

fn two_provider_config(a: &Mock, a_env: &str, b: &Mock, b_env: &str, server: &str) -> String {
    format!(
        r#"
[server]
{server}

[providers.a]
base_url = "http://{a}/"
api_key_env = "{a_env}"

[providers.b]
base_url = "http://{b}/"
api_key_env = "{b_env}"

[models]
"my-model" = ["a:real-a", "b:real-b"]
"#,
        a = a.addr,
        b = b.addr,
        a_env = a_env,
        b_env = b_env,
        server = server,
    )
}

const BODY_OK_A: &str = r#"{"id":"resp-a","choices":[{"delta":{"content":"from-a"}}]}"#;
const BODY_OK_B: &str = r#"{"id":"resp-b","choices":[{"delta":{"content":"from-b"}}]}"#;

fn json_ok(status: u16, reason: &'static str, body: &str) -> Body {
    Body::Fixed {
        status,
        reason,
        ctype: "application/json",
        body: body.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn falls_back_on_rate_limit() {
    let a = start_mock(json_ok(429, "Too Many Requests", r#"{"error":{"message":"Rate limit reached"}}"#));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    let env_a = "IT_RATE_A_KEY";
    let env_b = "IT_RATE_B_KEY";
    std::env::set_var(env_a, "key-a");
    std::env::set_var(env_b, "key-b");

    let gw = start_gateway(&two_provider_config(&a, env_a, &b, env_b, "cooldown_secs = 600"));
    let resp = post_chat(gw, r#"{"model":"my-model","messages":[{"role":"user","content":"hi"}]}"#);

    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert!(body_of(&resp).contains("resp-b"), "body: {}", body_of(&resp));
    assert_eq!(a.hit_count(), 1, "provider A should have been tried once");
    assert_eq!(b.hit_count(), 1);

    // The alias must be rewritten to the upstream model name.
    let b_body = String::from_utf8_lossy(&b.last_body()).into_owned();
    assert!(b_body.contains(r#""model":"real-b""#), "b_body: {b_body}");
    assert!(!b_body.contains("my-model"), "b_body: {b_body}");
}

#[test]
fn falls_back_on_server_error() {
    let a = start_mock(json_ok(500, "Internal Server Error", "boom"));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_500_A_KEY", "ka");
    std::env::set_var("IT_500_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_500_A_KEY",
        &b,
        "IT_500_B_KEY",
        "cooldown_secs = 600",
    ));
    let resp = post_chat(gw, r#"{"model":"my-model","stream":false}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert!(body_of(&resp).contains("resp-b"));
    assert_eq!(a.hit_count(), 1);
    assert_eq!(b.hit_count(), 1);
}

#[test]
fn falls_back_on_connection_failure() {
    // Reserve a port and release it so nothing listens there.
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_CONN_B_KEY", "kb");

    let cfg = format!(
        r#"
[server]
cooldown_secs = 600

[providers.a]
base_url = "http://{dead}/"
api_key_env = "IT_CONN_A_KEY"

[providers.b]
base_url = "http://{b}/"
api_key_env = "IT_CONN_B_KEY"

[models]
"my-model" = ["a:real-a", "b:real-b"]
"#,
        dead = dead,
        b = b.addr,
    );
    std::env::set_var("IT_CONN_A_KEY", "ka");
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"my-model"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert!(body_of(&resp).contains("resp-b"));
    assert_eq!(b.hit_count(), 1);
}

#[test]
fn daily_quota_triggers_cooldown() {
    let a = start_mock(json_ok(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Daily quota exceeded. Try again tomorrow."}}"#,
    ));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_QUOTA_A_KEY", "ka");
    std::env::set_var("IT_QUOTA_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_QUOTA_A_KEY",
        &b,
        "IT_QUOTA_B_KEY",
        "cooldown_secs = 3600",
    ));
    let body = r#"{"model":"my-model"}"#;

    // Request 1: A reports the daily quota -> cooled down, B serves.
    let r1 = post_chat(gw, body);
    assert_eq!(status_of(&r1), 200, "r1: {r1}");
    assert_eq!(a.hit_count(), 1);
    assert_eq!(b.hit_count(), 1);

    // Request 2: A must be skipped entirely (cooldown) — B serves again.
    let r2 = post_chat(gw, body);
    assert_eq!(status_of(&r2), 200, "r2: {r2}");
    assert_eq!(a.hit_count(), 1, "cooled-down provider A must not be called again");
    assert_eq!(b.hit_count(), 2);
}

#[test]
fn custom_quota_pattern_triggers_cooldown() {
    // Provider uses wording the built-in list does not know; the user added
    // it to server.quota_patterns.
    let a = start_mock(json_ok(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"plumbus budget exhausted for today"}}"#,
    ));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_PAT_A_KEY", "ka");
    std::env::set_var("IT_PAT_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_PAT_A_KEY",
        &b,
        "IT_PAT_B_KEY",
        "cooldown_secs = 3600\nquota_patterns = [\"plumbus budget\"]",
    ));
    let body = r#"{"model":"my-model"}"#;

    let r1 = post_chat(gw, body);
    assert_eq!(status_of(&r1), 200, "r1: {r1}");
    assert_eq!(a.hit_count(), 1);

    // Custom pattern matched -> A cooled down -> skipped on the next request.
    let r2 = post_chat(gw, body);
    assert_eq!(status_of(&r2), 200, "r2: {r2}");
    assert_eq!(a.hit_count(), 1, "provider A must be skipped after custom-pattern quota");
    assert_eq!(b.hit_count(), 2);
}

#[test]
fn provider_scope_cooldown_skips_whole_provider() {
    // Daily limits are often account-wide: with cooldown_scope = "provider",
    // a quota error on ONE model must skip ALL models of that provider.
    let a = start_mock(json_ok(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Daily quota exceeded"}}"#,
    ));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_SCOPE_A_KEY", "ka");
    std::env::set_var("IT_SCOPE_B_KEY", "kb");

    let cfg = format!(
        r#"
[server]
cooldown_secs = 3600
cooldown_scope = "provider"

[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_SCOPE_A_KEY"

[providers.b]
base_url = "http://{b}/"
api_key_env = "IT_SCOPE_B_KEY"

[models]
"one" = ["a:real-a", "b:real-b"]
"two" = ["a:second-a", "b:second-b"]
"#,
        a = a.addr,
        b = b.addr,
    );
    let gw = start_gateway(&cfg);

    let r1 = post_chat(gw, r#"{"model":"one"}"#);
    assert_eq!(status_of(&r1), 200, "r1: {r1}");
    assert_eq!(a.hit_count(), 1);

    // Different alias, same provider A: must be skipped provider-wide.
    let r2 = post_chat(gw, r#"{"model":"two"}"#);
    assert_eq!(status_of(&r2), 200, "r2: {r2}");
    assert!(
        a.hit_count() == 1,
        "cooldown_scope=provider must skip provider A for ALL its models, hits={}",
        a.hit_count()
    );
    assert_eq!(b.hit_count(), 2);
}

#[test]
fn all_quota_failures_return_503_with_retry_after() {
    let a = start_mock(json_ok(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Daily quota exceeded for your plan"}}"#,
    ));
    let b = start_mock(json_ok(
        403,
        "Forbidden",
        r#"{"error":{"message":"You have exceeded your daily requests limit"}}"#,
    ));
    std::env::set_var("IT_ALLQ_A_KEY", "ka");
    std::env::set_var("IT_ALLQ_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_ALLQ_A_KEY",
        &b,
        "IT_ALLQ_B_KEY",
        "cooldown_secs = 3600",
    ));
    let resp = post_chat(gw, r#"{"model":"my-model"}"#);
    assert_eq!(status_of(&resp), 503, "resp: {resp}");
    assert!(resp.to_lowercase().contains("retry-after:"), "headers: {resp}");
    let b_body = body_of(&resp);
    assert!(b_body.contains("upstream_quota_exceeded"), "body: {b_body}");
    assert!(b_body.contains("a/real-a") && b_body.contains("b/real-b"), "body: {b_body}");
}

#[test]
fn all_upstreams_fail_returns_502_with_details() {
    let a = start_mock(json_ok(429, "Too Many Requests", r#"{"error":{"message":"Rate limit hit"}}"#));
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    std::env::set_var("IT_502_A_KEY", "ka");
    std::env::set_var("IT_502_B_KEY", "kb");

    let cfg = format!(
        r#"
[server]
cooldown_secs = 600

[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_502_A_KEY"

[providers.b]
base_url = "http://{dead}/"
api_key_env = "IT_502_B_KEY"

[models]
"my-model" = ["a:real-a", "b:real-b"]
"#,
        a = a.addr,
        dead = dead,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"my-model"}"#);
    assert_eq!(status_of(&resp), 502, "resp: {resp}");
    let b = body_of(&resp);
    assert!(b.contains("rate limited"), "body: {b}");
    assert!(b.contains("connection failure"), "body: {b}");
    assert!(b.contains("All upstream attempts failed"), "body: {b}");
}

#[test]
fn streaming_falls_back_and_passes_sse_through() {
    let a = start_mock(json_ok(503, "Service Unavailable", "maintenance"));
    let b = start_mock(Body::Stream {
        status: 200,
        reason: "OK",
        ctype: "text/event-stream",
        parts: vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n".to_string(),
            "data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\ndata: [DONE]\n\n"
                .to_string(),
        ],
        delay_ms: 80,
    });
    std::env::set_var("IT_SSE_A_KEY", "ka");
    std::env::set_var("IT_SSE_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_SSE_A_KEY",
        &b,
        "IT_SSE_B_KEY",
        "cooldown_secs = 600",
    ));
    let resp = post_chat(gw, r#"{"model":"my-model","stream":true}"#);

    assert!(resp.starts_with("HTTP/1.1 200"), "resp: {resp}");
    assert!(resp.to_lowercase().contains("content-type: text/event-stream"), "resp head");
    assert!(
        resp.to_lowercase().contains("transfer-encoding: chunked"),
        "resp head: {resp}"
    );
    let hello = resp.find("Hello").expect("first event present");
    let world = resp.find(" world").expect("second event present");
    assert!(hello < world, "events must arrive in order: {resp}");
    assert!(resp.contains("[DONE]"), "resp: {resp}");
    assert_eq!(a.hit_count(), 1);
    assert_eq!(b.hit_count(), 1);
}

#[test]
fn bad_request_stops_fallback() {
    let a = start_mock(json_ok(
        400,
        "Bad Request",
        r#"{"error":{"message":"temperature must be between 0 and 2","type":"invalid_request_error"}}"#,
    ));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("IT_400_A_KEY", "ka");
    std::env::set_var("IT_400_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_400_A_KEY",
        &b,
        "IT_400_B_KEY",
        "cooldown_secs = 600",
    ));
    let resp = post_chat(gw, r#"{"model":"my-model","temperature":9}"#);
    assert_eq!(status_of(&resp), 400, "resp: {resp}");
    assert!(body_of(&resp).contains("temperature must be between"), "body: {}", body_of(&resp));
    assert_eq!(b.hit_count(), 0, "client errors must not trigger fallback");
}

#[test]
fn missing_api_key_skips_provider() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    // Simulate a provider whose key was never exported.
    std::env::remove_var("IT_NOKEY_A_KEY");
    std::env::set_var("IT_NOKEY_B_KEY", "kb");

    let gw = start_gateway(&two_provider_config(
        &a,
        "IT_NOKEY_A_KEY",
        &b,
        "IT_NOKEY_B_KEY",
        "cooldown_secs = 600",
    ));
    let resp = post_chat(gw, r#"{"model":"my-model"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert!(body_of(&resp).contains("resp-b"));
    assert_eq!(a.hit_count(), 0, "provider without a key must not be called");
    assert_eq!(b.hit_count(), 1);
}

#[test]
fn unknown_model_returns_404_listing_aliases() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_404_A_KEY", "ka");
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_404_A_KEY"

[models]
"known-model" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"nope"}"#);
    assert_eq!(status_of(&resp), 404, "resp: {resp}");
    assert!(body_of(&resp).contains("model_not_found"), "body: {}", body_of(&resp));
    assert!(body_of(&resp).contains("known-model"), "body: {}", body_of(&resp));
}

#[test]
fn lists_models_and_health() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_LIST_A_KEY", "ka");
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_LIST_A_KEY"

[models]
"alpha" = ["a:real-a"]
"beta" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);

    let models = http_raw(
        gw,
        "GET /v1/models HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status_of(&models), 200, "{models}");
    let b = body_of(&models);
    assert!(b.contains(r#""alpha""#) && b.contains(r#""beta""#), "body: {b}");
    assert!(b.contains(r#""object":"list""#), "body: {b}");

    let health = http_raw(
        gw,
        "GET /health HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status_of(&health), 200, "{health}");
    assert!(body_of(&health).contains("ok"));
}

#[test]
fn gateway_api_key_enforced_when_configured() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_GW_A_KEY", "ka");
    std::env::set_var("IT_GW_CLIENT_KEY", "s3cret");
    let cfg = format!(
        r#"
[server]
gateway_api_key_env = "IT_GW_CLIENT_KEY"

[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_GW_A_KEY"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);

    // No key -> 401.
    let no_key = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&no_key), 401, "resp: {no_key}");

    // Wrong key -> 401.
    let wrong = http_raw(
        gw,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer nope\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"model\":\"m\"}",
    );
    assert_eq!(status_of(&wrong), 401, "resp: {wrong}");

    // Right key -> 200.
    let ok = http_raw(
        gw,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer s3cret\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"model\":\"m\"}",
    );
    assert_eq!(status_of(&ok), 200, "resp: {ok}");
    assert_eq!(a.hit_count(), 1, "only the authorized request reaches upstream");
}

#[test]
fn inline_api_key_used_when_no_env() {
    // Provider configured with a pasted key directly in config.toml — no
    // environment variable involved.
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::remove_var("IT_INLINE_ONLY_KEY");

    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "inline-secret-123"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert_eq!(a.hit_count(), 1);

    let head = a.last_head().to_lowercase();
    assert!(
        head.contains("authorization: bearer inline-secret-123"),
        "inline key must be sent, head: {head}"
    );
}

#[test]
fn env_key_overrides_inline_key() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_OVERRIDE_KEY", "from-env");

    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "from-config"
api_key_env = "IT_OVERRIDE_KEY"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");

    let head = a.last_head().to_lowercase();
    assert!(head.contains("authorization: bearer from-env"), "head: {head}");
    assert!(!head.contains("from-config"), "env must win, head: {head}");
}

#[test]
fn provider_without_any_key_is_skipped_and_reported() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::remove_var("IT_NOKEY_AT_ALL");
    std::env::set_var("IT_NOKEY_B_KEY", "kb");

    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_NOKEY_AT_ALL"

[providers.b]
base_url = "http://{b}/"
api_key_env = "IT_NOKEY_B_KEY"

[models]
"m" = ["a:real-a", "b:real-b"]
"#,
        a = a.addr,
        b = b.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert!(body_of(&resp).contains("resp-b"));
    assert_eq!(a.hit_count(), 0, "keyless provider must not be called");
    assert_eq!(b.hit_count(), 1);
}

#[test]
fn keep_alive_serves_multiple_requests_per_connection() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_KA_A_KEY", "ka");
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_KA_A_KEY"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);

    let mut s = TcpStream::connect(gw).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();

    // Request 1: ask to keep the connection alive.
    let body = r#"{"model":"m"}"#;
    let req1 = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req1.as_bytes()).unwrap();

    // Read the response head, then exactly Content-Length body bytes.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut tmp).unwrap();
        assert!(n > 0, "connection closed before response head");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    assert!(head.starts_with("HTTP/1.1 200"), "head: {head}");
    assert!(head.to_lowercase().contains("connection: keep-alive"), "head: {head}");
    let cl: usize = head
        .lines()
        .find(|l| l.to_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|v| v.trim().parse().ok())
        .expect("content-length");
    let mut body_bytes = buf[head_end..].to_vec();
    while body_bytes.len() < cl {
        let n = s.read(&mut tmp).unwrap();
        assert!(n > 0, "connection closed before full body");
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    body_bytes.truncate(cl);
    assert!(String::from_utf8_lossy(&body_bytes).contains("resp-a"));

    // Request 2 on the SAME socket, this time asking to close.
    let req2 = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req2.as_bytes()).unwrap();
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    let rest = String::from_utf8_lossy(&rest);
    assert!(rest.starts_with("HTTP/1.1 200"), "resp2: {rest}");
    assert!(rest.contains("resp-a"));

    assert_eq!(a.hit_count(), 2, "both requests must reach upstream");
}

#[test]
fn provider_custom_headers_are_sent() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    std::env::set_var("IT_HDR_A_KEY", "ka");
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key_env = "IT_HDR_A_KEY"
[providers.a.headers]
X-Custom = "hello"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    assert_eq!(a.hit_count(), 1);

    let head = a.last_head();
    assert!(
        head.to_lowercase().contains("x-custom: hello"),
        "custom header must be forwarded, head: {head}"
    );
    assert!(
        head.to_lowercase().contains("authorization: bearer ka"),
        "auth header must be forwarded, head: {head}"
    );
}

// ---------------------------------------------------------------------------
// Built-in web setup UI
// ---------------------------------------------------------------------------

use simpleapi::handler::AppState;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn temp_config_path(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "simpleapi-ui-e2e-{tag}-{}-{}.toml",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ))
}

/// Gateway backed by a real config FILE (so the setup UI can save + reload).
fn start_gateway_file(config_toml: &str, tag: &str) -> (SocketAddr, PathBuf) {
    std::env::set_var("NO_PROXY", "*");
    std::env::set_var("no_proxy", "*");

    let path = temp_config_path(tag);
    std::fs::write(&path, config_toml).expect("write temp config");
    let config = Config::parse(config_toml).expect("config parses");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway");
    let addr = listener.local_addr().unwrap();
    let state = AppState::new(config, path.clone(), None);
    thread::spawn(move || simpleapi::serve_state(listener, state));
    (addr, path)
}

fn get_path(addr: SocketAddr, path: &str) -> String {
    http_raw(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n"),
    )
}

fn post_json(addr: SocketAddr, path: &str, body: &str) -> String {
    http_raw(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

fn post_json_origin(addr: SocketAddr, path: &str, body: &str, origin: &str) -> String {
    http_raw(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: t\r\nOrigin: {origin}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

#[test]
fn ui_page_and_state_served_and_keys_never_leaked() {
    let cfg = r#"
[providers.a]
base_url = "http://127.0.0.1:1/"
api_key = "sk-should-never-appear-in-json"

[models]
"m" = ["a:model-x"]
"#;
    let (addr, path) = start_gateway_file(cfg, "page");

    let page = get_path(addr, "/setup");
    assert!(page.starts_with("HTTP/1.1 200"), "page: {page}");
    assert!(page.contains("text/html"));
    assert!(page.contains("/api/setup/provider"));

    let root = get_path(addr, "/");
    assert!(root.starts_with("HTTP/1.1 200"), "root: {root}");

    let state = get_path(addr, "/api/setup/state");
    assert!(state.starts_with("HTTP/1.1 200"), "state: {state}");
    let body = body_of(&state);
    assert!(body.contains("\"name\":\"a\""), "body: {body}");
    assert!(body.contains("\"alias\":\"m\""), "body: {body}");
    assert!(
        !body.contains("sk-should-never-appear-in-json"),
        "API key leaked in state: {body}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn ui_add_provider_and_alias_hot_reload_without_restart() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));

    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "ka"

[models]
"old" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let (gw, path) = start_gateway_file(&cfg, "reload");

    // Old alias works before any UI change.
    let resp = post_chat(gw, r#"{"model":"old"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");

    // Add a second provider + alias through the UI API.
    let r = post_json(
        gw,
        "/api/setup/provider",
        &format!(
            r#"{{"name":"b","base_url":"http://{b}/","api_key":"kb"}}"#,
            b = b.addr
        ),
    );
    assert!(r.contains("HTTP/1.1 200"), "add provider: {r}");
    assert!(r.contains("\"ok\":true"), "add provider: {r}");

    let r = post_json(
        gw,
        "/api/setup/model",
        r#"{"alias":"new","entries":["b:real-b"]}"#,
    );
    assert!(r.contains("HTTP/1.1 200"), "add model: {r}");
    assert!(r.contains("\"ok\":true"), "add model: {r}");

    // THE POINT: the new alias routes immediately — no restart.
    let resp = post_chat(gw, r#"{"model":"new"}"#);
    assert_eq!(status_of(&resp), 200, "hot-reload chat: {resp}");
    assert!(body_of(&resp).contains("resp-b"), "body: {resp}");
    assert_eq!(b.hit_count(), 1);

    // State reflects both; the saved file contains both; no keys inside JSON.
    let state = body_of(&get_path(gw, "/api/setup/state")).to_string();
    assert!(state.contains("\"name\":\"b\""), "state: {state}");
    assert!(state.contains("\"alias\":\"new\""), "state: {state}");
    assert!(!state.contains("\"ka\"") && !state.contains("\"kb\""), "state: {state}");
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("api_key = \"kb\""), "file: {file}");

    // Duplicate provider rejected cleanly.
    let r = post_json(
        gw,
        "/api/setup/provider",
        &format!(
            r#"{{"name":"b","base_url":"http://{b}/","api_key":"kb2"}}"#,
            b = b.addr
        ),
    );
    assert!(r.contains("HTTP/1.1 400"), "duplicate must 400: {r}");

    // Cross-origin POST rejected (CSRF guard).
    let r = post_json_origin(
        gw,
        "/api/setup/model",
        r#"{"alias":"evil","entries":["b:x"]}"#,
        "http://evil.example",
    );
    assert!(r.contains("HTTP/1.1 403"), "cross-origin must 403: {r}");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn ui_bootstrap_from_empty_config_to_working_chat() {
    // No config file at all — exactly what a first-time user faces.
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    std::env::set_var("NO_PROXY", "*");

    let path = temp_config_path("bootstrap");
    let _ = std::fs::remove_file(&path);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = AppState::new(Config::empty(), path.clone(), None);
    thread::spawn(move || simpleapi::serve_state(listener, state));

    // The page loads with zero configuration.
    let page = get_path(addr, "/setup");
    assert!(page.starts_with("HTTP/1.1 200"), "page: {page}");

    // Add the first provider, then the first alias, then chat — all via UI.
    let r = post_json(
        addr,
        "/api/setup/provider",
        &format!(
            r#"{{"name":"first","base_url":"http://{b}/","api_key":"k1"}}"#,
            b = b.addr
        ),
    );
    assert!(r.contains("\"ok\":true"), "first provider: {r}");

    let r = post_json(
        addr,
        "/api/setup/model",
        r#"{"alias":"hello","entries":["first:real-b"]}"#,
    );
    assert!(r.contains("\"ok\":true"), "first alias: {r}");

    let resp = post_chat(addr, r#"{"model":"hello"}"#);
    assert_eq!(status_of(&resp), 200, "bootstrap chat: {resp}");
    assert!(body_of(&resp).contains("resp-b"), "body: {resp}");

    // File exists on disk with both entries (ready for `simpleapi` next time).
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("[providers.first]") && file.contains("hello ="), "file: {file}");
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Observability (X-Request-Id, /v1/stats) and role normalization
// ---------------------------------------------------------------------------

#[test]
fn chat_responses_carry_request_id_and_stats_update() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "ka"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);

    // Stats before any traffic: empty but well-formed.
    let s0 = get_path(gw, "/v1/stats");
    assert!(s0.starts_with("HTTP/1.1 200"), "s0: {s0}");
    assert!(body_of(&s0).contains(r#""requests":0"#), "s0: {s0}");

    // Successful chat: X-Request-Id on the response, counters move.
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    let lower = resp.to_lowercase();
    assert!(lower.contains("x-request-id:"), "missing request id: {resp}");
    let s1 = body_of(&get_path(gw, "/v1/stats")).to_string();
    assert!(s1.contains(r#""requests":1"#), "s1: {s1}");
    assert!(s1.contains(r#""name":"a""#), "s1: {s1}");
    assert!(s1.contains(r#""ok":1"#), "s1: {s1}");
    assert!(s1.contains(r#""attempts":1"#), "s1: {s1}");

    // 404 (unknown model) also carries the header — errors are traceable too.
    let resp404 = post_chat(gw, r#"{"model":"nope"}"#);
    assert_eq!(status_of(&resp404), 404, "resp404: {resp404}");
    assert!(
        resp404.to_lowercase().contains("x-request-id:"),
        "404 missing request id: {resp404}"
    );

    // Two different responses get different ids.
    let id_of = |r: &str| -> String {
        r.lines()
            .find(|l| l.to_lowercase().starts_with("x-request-id:"))
            .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
            .unwrap_or_default()
    };
    let id1 = id_of(&resp);
    let id2 = id_of(&resp404);
    assert!(!id1.is_empty() && id1 != id2, "ids: {id1:?} vs {id2:?}");
}

#[test]
fn stats_expose_quota_cooldown_and_error_counts() {
    let a = start_mock(json_ok(
        429,
        "Too Many Requests",
        r#"{"error":{"message":"Daily quota exceeded. Try again tomorrow."}}"#,
    ));
    let b = start_mock(json_ok(200, "OK", BODY_OK_B));
    let cfg = format!(
        r#"
[providers.quotaed]
base_url = "http://{a}/"
api_key = "ka"

[providers.good]
base_url = "http://{b}/"
api_key = "kb"

[models]
"m" = ["quotaed:real-quota", "good:real-good"]
"#,
        a = a.addr,
        b = b.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "fallback should succeed: {resp}");

    let s = body_of(&get_path(gw, "/v1/stats")).to_string();
    assert!(s.contains(r#""name":"quotaed""#), "s: {s}");
    assert!(s.contains(r#""quota exceeded":1"#), "s: {s}");
    assert!(s.contains(r#""name":"good""#), "s: {s}");
    assert!(s.contains(r#""ok":1"#), "s: {s}");
    // The quota cooldown is visible with a remaining duration.
    assert!(
        s.contains(r#""cooldown_secs":3600"#) || s.contains(r#""cooldown_secs":35"#),
        "cooldown should be ~3600s: {s}"
    );
}

#[test]
fn developer_role_rewritten_before_forwarding() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "ka"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);

    let resp = post_chat(
        gw,
        r#"{"model":"m","messages":[{"role":"developer","content":"be brief"},{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(status_of(&resp), 200, "resp: {resp}");

    let sent = String::from_utf8_lossy(&a.last_body()).into_owned();
    assert!(
        !sent.contains("\"developer\""),
        "developer role leaked upstream: {sent}"
    );
    assert!(
        sent.contains(r#"{"role":"system","content":"be brief"}"#),
        "system role missing: {sent}"
    );
    assert!(
        sent.contains(r#"{"role":"user","content":"hi"}"#),
        "user role untouched: {sent}"
    );
    // Model rewrite still happens on the normalized body.
    assert!(sent.contains(r#""model":"real-a""#), "model rewrite lost: {sent}");
}

#[test]
fn via_header_names_serving_provider() {
    let a = start_mock(json_ok(200, "OK", BODY_OK_A));
    let cfg = format!(
        r#"
[providers.a]
base_url = "http://{a}/"
api_key = "ka"

[models]
"m" = ["a:real-a"]
"#,
        a = a.addr,
    );
    let gw = start_gateway(&cfg);
    let resp = post_chat(gw, r#"{"model":"m"}"#);
    assert_eq!(status_of(&resp), 200, "resp: {resp}");
    let via = resp
        .lines()
        .find(|l| l.to_lowercase().starts_with("x-simpleapi-via:"))
        .expect("X-SimpleApi-Via header missing")
        .to_string();
    assert!(via.contains("a/real-a"), "via: {via}");
    assert!(via.contains("attempt 1"), "via: {via}");
}
