//! Upstream HTTP transport built on the system `curl` binary.
//!
//! Design note: the gateway itself is std-only (no TLS stack, no HTTP client
//! crate), so every upstream call is delegated to `curl`, which handles HTTPS,
//! HTTP/2, proxies, and connection pooling details. Each attempt spawns one
//! curl process whose stdin carries the request body and whose stdout carries
//! the response (headers first, thanks to `-i`, then the de-chunked body).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;

const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Build the upstream chat-completions URL from a provider base URL.
pub fn join_url(base_url: &str, suffix: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with(suffix) {
        base.to_string()
    } else {
        format!("{base}{suffix}")
    }
}

#[derive(Debug)]
pub struct UpstreamError {
    /// curl exit code (nonzero) or -1 if curl could not be spawned.
    pub curl_exit: i32,
    /// Human-readable detail (curl stderr or spawn error).
    pub message: String,
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.curl_exit > 0 {
            write!(f, "curl exit {}: {}", self.curl_exit, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

#[derive(Debug)]
pub enum ReadBodyError {
    /// Upstream response exceeds the configured limit.
    TooLarge(usize),
    Io(io::Error),
}

impl From<io::Error> for ReadBodyError {
    fn from(e: io::Error) -> Self {
        ReadBodyError::Io(e)
    }
}

pub struct UpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    reader: BufReader<ChildStdout>,
    child: Child,
    stderr: Option<JoinHandle<Vec<u8>>>,
    /// Content-Length from upstream headers, when present.
    content_length: Option<u64>,
}

impl UpstreamResponse {
    /// First value of a response header (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    fn take_stderr(&mut self) -> String {
        match self.stderr.take().and_then(|h| h.join().ok()) {
            Some(buf) => String::from_utf8_lossy(&buf).trim().to_string(),
            None => String::new(),
        }
    }

    fn reap_kill(&mut self) -> i32 {
        let _ = self.child.kill();
        let code = self
            .child
            .wait()
            .map(|s| s.code().unwrap_or(-1))
            .unwrap_or(-1);
        let _ = self.take_stderr();
        code
    }

    fn reap_wait(&mut self) -> i32 {
        let code = self
            .child
            .wait()
            .map(|s| s.code().unwrap_or(-1))
            .unwrap_or(-1);
        let _ = self.take_stderr();
        code
    }

    /// Buffer the whole response body.
    ///
    /// * When upstream sent `Content-Length`, exactly that many bytes are
    ///   read; reaching them counts as success even if curl is still winding
    ///   down (curl is then killed and its exit code ignored).
    /// * Otherwise the body is read until EOF and curl's exit code is
    ///   reported — a nonzero code means the transfer failed mid-body.
    ///
    /// Returns `(body, curl_exit)` where `curl_exit == 0` means "clean".
    pub fn read_body(mut self, limit: usize) -> Result<(Vec<u8>, i32), ReadBodyError> {
        let mut out = Vec::new();
        if let Some(cl) = self.content_length {
            if cl as usize > limit {
                self.reap_kill();
                return Err(ReadBodyError::TooLarge(limit));
            }
            let cl = cl as usize;
            let mut buf = [0u8; 16 * 1024];
            while out.len() < cl {
                let n = self.reader.read(&mut buf)?;
                if n == 0 {
                    // Premature EOF: report the transport failure.
                    let code = self.reap_wait();
                    return Ok((out, if code == 0 { 52 } else { code }));
                }
                out.extend_from_slice(&buf[..n.min(cl - out.len())]);
            }
            self.reap_kill();
            Ok((out, 0))
        } else {
            let mut buf = [0u8; 16 * 1024];
            loop {
                let n = self.reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                if out.len() + n > limit {
                    self.reap_kill();
                    return Err(ReadBodyError::TooLarge(limit));
                }
                out.extend_from_slice(&buf[..n]);
            }
            let code = self.reap_wait();
            Ok((out, code))
        }
    }

    /// Hand the body reader over for streaming (used for SSE responses).
    /// The caller must drive the returned [`StreamBody`] to completion.
    pub fn into_stream(self) -> StreamBody {
        StreamBody {
            reader: self.reader,
            child: Some(self.child),
            stderr: self.stderr,
        }
    }
}

/// A streaming upstream body. Reads return as soon as bytes arrive (curl is
/// started with `-N`), which keeps SSE latency low.
pub struct StreamBody {
    reader: BufReader<ChildStdout>,
    child: Option<Child>,
    stderr: Option<JoinHandle<Vec<u8>>>,
}

impl Read for StreamBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl StreamBody {
    /// Stop the stream and reap the curl process. Returns curl's exit code
    /// (`0` after a clean end-of-stream, nonzero on transport failure) — the
    /// caller uses it to decide whether to terminate the client's chunked
    /// response cleanly or drop the connection so the client sees truncation.
    pub fn finish(mut self) -> i32 {
        let code = match self.child.take() {
            Some(mut c) => {
                let _ = c.kill(); // no-op if curl already exited
                c.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
            }
            None => -1,
        };
        if let Some(h) = self.stderr.take() {
            let _ = h.join();
        }
        code
    }
}

impl Drop for StreamBody {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // stderr thread exits on its own once the process is gone
        drop(self.stderr.take());
    }
}

/// Perform one upstream attempt. Headers are sent in the order given;
/// `Content-Type: application/json`, `Expect:` suppression, and the request
/// body are added here.
pub fn call(url: &str, headers: &[String], body: &[u8], timeout_secs: u64) -> Result<UpstreamResponse, UpstreamError> {
    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("-N") // no buffering: stream bytes as they arrive
        .arg("-i") // include response headers so we can classify status
        .arg("--connect-timeout")
        .arg("10")
        .arg("--max-time")
        .arg(timeout_secs.to_string())
        .arg("-X")
        .arg("POST")
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-H")
        .arg("Accept: */*")
        .arg("-H")
        .arg("Expect:") // never wait for a 100-continue round trip
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for h in headers {
        cmd.arg("-H").arg(h);
    }
    cmd.arg("--data-binary").arg("@-").arg("--").arg(url);

    let mut child = cmd.spawn().map_err(|e| UpstreamError {
        curl_exit: -1,
        message: format!("failed to spawn curl (is curl installed?): {e}"),
    })?;

    // Drain stderr on a side thread so curl can never block on a full pipe.
    let stderr_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });

    // Write the request body. If curl dies early (DNS/connect failure) this
    // surfaces as EPIPE, which we translate into a connection failure below.
    let write_res = {
        let mut stdin = child.stdin.take().expect("stdin piped");
        let r = stdin.write_all(body);
        // Dropping stdin sends EOF so curl can finish the request.
        r
    };
    if let Err(e) = write_res {
        let code = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
        if let Some(h) = stderr_handle {
            let _ = h.join();
        }
        return Err(UpstreamError {
            curl_exit: if code == 0 { 7 } else { code },
            message: format!("failed writing request body to curl: {e}"),
        });
    }

    let stdout = child.stdout.take().expect("stdout piped");
    let mut reader = BufReader::new(stdout);

    // Read response header block(s). Skip 1xx interim responses.
    let (status, headers) = match read_header_block(&mut reader) {
        Ok(block) => block,
        Err(e) => {
            // EOF/IO before any status line: transport-level failure.
            let _ = child.kill();
            let code = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
            let msg = stderr_handle
                .and_then(|h| h.join().ok())
                .map(|b| String::from_utf8_lossy(&b).trim().to_string())
                .unwrap_or_default();
            return Err(UpstreamError {
                curl_exit: if code == 0 { 52 } else { code },
                message: if msg.is_empty() {
                    format!("no response from upstream ({e})")
                } else {
                    msg
                },
            });
        }
    };

    // Skip interim (1xx) blocks, e.g. "HTTP/1.1 100 Continue".
    let mut status = status;
    let mut headers = headers;
    while (100..200).contains(&status) {
        match read_header_block(&mut reader) {
            Ok((s, h)) => {
                status = s;
                headers = h;
            }
            Err(e) => {
                let _ = child.kill();
                let code = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(UpstreamError {
                    curl_exit: if code == 0 { 52 } else { code },
                    message: format!("upstream closed connection mid-response ({e})"),
                });
            }
        }
    }

    let content_length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok());

    Ok(UpstreamResponse {
        status,
        headers,
        reader,
        child,
        stderr: stderr_handle,
        content_length,
    })
}

/// Read one `HTTP/...` header block (through the blank line). Returns the
/// status code and header list.
fn read_header_block(reader: &mut BufReader<ChildStdout>) -> Result<(u16, Vec<(String, String)>), io::Error> {
    let mut first = Vec::new();
    let n = reader.read_until(b'\n', &mut first)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"));
    }
    let status_line = String::from_utf8_lossy(&first);
    let status_line = status_line.trim();
    // e.g. "HTTP/1.1 429 Too Many Requests"
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed status line: {status_line}"),
            )
        })?;

    let mut headers = Vec::new();
    let mut total = first.len();
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed during headers",
            ));
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response headers too large",
            ));
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if text.is_empty() {
            break; // end of header block
        }
        if let Some((k, v)) = text.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((status, headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_url_cases() {
        assert_eq!(
            join_url("https://api.deepseek.com/v1", "/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://api.deepseek.com/v1/", "/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://x", "/chat/completions"),
            "https://x/chat/completions"
        );
        // Already a full endpoint URL: used as-is.
        assert_eq!(
            join_url("https://x/v1/chat/completions", "/chat/completions"),
            "https://x/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://x/v1/chat/completions/", "/chat/completions"),
            "https://x/v1/chat/completions"
        );
    }
}
