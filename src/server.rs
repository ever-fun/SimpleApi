//! Minimal HTTP/1.1 server plumbing: request parsing (including chunked
//! request bodies) and response writing (content-length and chunked).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, TcpListener};

const MAX_HEAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Other,
}

#[derive(Debug)]
pub struct Request {
    pub method: Method,
    /// Raw request target (e.g. `/v1/chat/completions?foo=1`).
    pub target: String,
    pub path: String,
    pub version: String,
    pub headers: Vec<(String, String)>, // names lower-cased
    pub body: Vec<u8>,
    pub keep_alive: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub enum ReadError {
    /// Peer closed before sending anything (clean keep-alive end).
    Closed,
    /// Malformed or oversized request — a 4xx response should be sent.
    BadRequest(String),
    PayloadTooLarge(usize),
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ReadError::Closed
        } else {
            ReadError::Io(e)
        }
    }
}

/// One client connection: reads requests and writes responses, honoring
/// keep-alive.
pub struct Conn {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    pub requests_served: usize,
    pub max_requests: usize,
}

impl Conn {
    pub fn new(stream: TcpStream, max_requests: usize) -> io::Result<Conn> {
        let writer = stream.try_clone()?;
        let reader = BufReader::new(stream);
        Ok(Conn {
            reader,
            writer,
            requests_served: 0,
            max_requests,
        })
    }

    /// Set the read timeout used while waiting for the next request.
    pub fn set_read_timeout(&self, t: Option<std::time::Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(t)
    }

    /// Read one full request. Returns `None` on a clean EOF between requests.
    pub fn read_request(&mut self, max_body: usize) -> Result<Option<Request>, ReadError> {
        // --- head ---
        let mut head = Vec::new();
        loop {
            let mut line = Vec::new();
            let n = self.reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                if head.is_empty() {
                    return Ok(None); // clean close between requests
                }
                return Err(ReadError::BadRequest(
                    "connection closed mid-request".into(),
                ));
            }
            head.extend_from_slice(&line);
            if head.len() > MAX_HEAD_BYTES {
                return Err(ReadError::BadRequest("request headers too large".into()));
            }
            if line == b"\r\n" || line == b"\n" {
                break;
            }
        }

        let head_text = String::from_utf8_lossy(&head);
        let mut lines = head_text.split("\r\n").flat_map(|l| l.split('\n'));
        let request_line = lines.next().unwrap_or("").trim();
        let mut parts = request_line.split_whitespace();
        let method_s = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("").to_string();
        let version = parts.next().unwrap_or("HTTP/1.1").to_string();
        if target.is_empty() || !version.starts_with("HTTP/") {
            return Err(ReadError::BadRequest("malformed request line".into()));
        }
        let method = match method_s {
            "GET" => Method::Get,
            "POST" => Method::Post,
            _ => Method::Other,
        };

        let mut headers = Vec::new();
        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once(':') else {
                return Err(ReadError::BadRequest(format!("malformed header: {line}")));
            };
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }

        // Keep-alive semantics.
        let connection = headers
            .iter()
            .find(|(k, _)| k == "connection")
            .map(|(_, v)| v.to_ascii_lowercase());
        let keep_alive = match version.as_str() {
            "HTTP/1.0" => connection.as_deref() == Some("keep-alive"),
            _ => connection.as_deref() != Some("close"),
        };

        // `Expect: 100-continue`: reply BEFORE reading the body — clients that
        // send Expect wait for this interim response before transmitting.
        if headers.iter().any(|(k, _)| k == "expect") {
            self.write_interim("HTTP/1.1 100 Continue")?;
        }

        // --- body ---
        let te = headers
            .iter()
            .find(|(k, _)| k == "transfer-encoding")
            .map(|(_, v)| v.to_ascii_lowercase());
        let body = if let Some(te) = te {
            if te.contains("chunked") {
                self.read_chunked_body(max_body)?
            } else {
                return Err(ReadError::BadRequest(format!(
                    "unsupported transfer-encoding: {te}"
                )));
            }
        } else if let Some(cl) = headers.iter().find(|(k, _)| k == "content-length") {
            let cl: usize = cl.1.parse().map_err(|_| {
                ReadError::BadRequest("invalid content-length".into())
            })?;
            if cl > max_body {
                // Drain is intentionally skipped: we close the connection.
                return Err(ReadError::PayloadTooLarge(max_body));
            }
            let mut buf = vec![0u8; cl];
            self.reader.read_exact(&mut buf)?;
            buf
        } else {
            Vec::new()
        };

        // (Expect handling happened above, before the body was read.)

        let path = target.split('?').next().unwrap_or("/").to_string();

        self.requests_served += 1;
        Ok(Some(Request {
            method,
            target,
            path,
            version,
            headers,
            body,
            keep_alive,
        }))
    }

    fn read_chunked_body(&mut self, max_body: usize) -> Result<Vec<u8>, ReadError> {
        let mut out = Vec::new();
        loop {
            let mut line = Vec::new();
            let n = self.reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                return Err(ReadError::BadRequest("connection closed in chunk size".into()));
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim();
            let hex = text.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16)
                .map_err(|_| ReadError::BadRequest(format!("invalid chunk size: {hex}")))?;
            if size == 0 {
                // Trailer section: read lines until the final empty line.
                loop {
                    let mut tline = Vec::new();
                    let n = self.reader.read_until(b'\n', &mut tline)?;
                    if n == 0 || tline == b"\r\n" || tline == b"\n" {
                        break;
                    }
                }
                break;
            }
            if out.len() + size > max_body {
                return Err(ReadError::PayloadTooLarge(max_body));
            }
            let mut chunk = vec![0u8; size];
            self.reader.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk);
            // trailing CRLF after chunk data
            let mut crlf = [0u8; 2];
            self.reader.read_exact(&mut crlf)?;
        }
        Ok(out)
    }

    // --- writing ---

    pub fn write_interim(&mut self, line: &str) -> io::Result<()> {
        self.writer
            .write_all(format!("{line}\r\n\r\n").as_bytes())?;
        self.writer.flush()
    }

    /// Write a complete response with `Content-Length`.
    pub fn write_response(
        &mut self,
        status: u16,
        reason: &str,
        extra_headers: &[(String, String)],
        body: &[u8],
        keep_alive: bool,
    ) -> io::Result<()> {
        let mut out = Vec::with_capacity(body.len() + 256);
        out.extend_from_slice(format!("HTTP/1.1 {status} {reason}\r\n").as_bytes());
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        out.extend_from_slice(
            format!("Connection: {}\r\n", if keep_alive { "keep-alive" } else { "close" }).as_bytes(),
        );
        out.extend_from_slice(b"Server: simpleapi\r\n");
        out.extend_from_slice(format!("Date: {}\r\n", crate::log::http_date()).as_bytes());
        for (k, v) in extra_headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
        self.writer.write_all(&out)?;
        self.writer.flush()
    }

    /// Write response head for a chunked (streaming) body.
    pub fn write_stream_head(
        &mut self,
        status: u16,
        reason: &str,
        extra_headers: &[(String, String)],
        keep_alive: bool,
    ) -> io::Result<()> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(format!("HTTP/1.1 {status} {reason}\r\n").as_bytes());
        out.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        out.extend_from_slice(format!("Connection: {}\r\n", if keep_alive { "keep-alive" } else { "close" }).as_bytes());
        out.extend_from_slice(b"Server: simpleapi\r\n");
        out.extend_from_slice(format!("Date: {}\r\n", crate::log::http_date()).as_bytes());
        for (k, v) in extra_headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        self.writer.write_all(&out)?;
        self.writer.flush()
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut out = Vec::with_capacity(data.len() + 16);
        out.extend_from_slice(format!("{:X}\r\n", data.len()).as_bytes());
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        self.writer.write_all(&out)?;
        self.writer.flush()
    }

    pub fn finish_chunks(&mut self) -> io::Result<()> {
        self.writer.write_all(b"0\r\n\r\n")?;
        self.writer.flush()
    }

    /// Deliberately terminate a stream without the final chunk so the client
    /// observes truncation (used when the upstream dies mid-stream).
    pub fn abort_stream(&mut self) {
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }

    pub fn close(self) {
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }

    pub fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.writer.peer_addr().ok()
    }
}

/// Bind the configured address, returning the listener.
pub fn bind(addr: &str) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(false)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = l.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (client, server)
    }

    #[test]
    fn reads_simple_post() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: 7\r\n\r\n{\"a\":1}",
            )
            .unwrap();
        let req = conn.read_request(1024).unwrap().unwrap();
        assert!(matches!(req.method, Method::Post));
        assert_eq!(req.path, "/v1/chat/completions");
        assert_eq!(req.body, b"{\"a\":1}");
        assert!(req.keep_alive);
        assert_eq!(req.header("host"), Some("x"));
    }

    #[test]
    fn reads_chunked_body() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        let raw = b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n3\r\n!!!\r\n0\r\n\r\n";
        client.write_all(raw).unwrap();
        let req = conn.read_request(1024).unwrap().unwrap();
        assert_eq!(req.body, b"hello!!!");
    }

    #[test]
    fn clean_eof_returns_none() {
        let (client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        drop(client);
        assert!(matches!(conn.read_request(1024), Ok(None)));
    }

    #[test]
    fn payload_too_large() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        client
            .write_all(b"POST /x HTTP/1.1\r\nContent-Length: 100\r\n\r\n")
            .unwrap();
        assert!(matches!(
            conn.read_request(10),
            Err(ReadError::PayloadTooLarge(10))
        ));
    }

    #[test]
    fn http10_default_close() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        client.write_all(b"GET / HTTP/1.0\r\n\r\n").unwrap();
        let req = conn.read_request(1024).unwrap().unwrap();
        assert!(!req.keep_alive);
    }

    #[test]
    fn response_roundtrip() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        conn.write_response(200, "OK", &[("Content-Type".into(), "application/json".into())], b"{}", false)
            .unwrap();
        conn.close();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Length: 2\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("\r\n\r\n{}"));
    }

    #[test]
    fn stream_head_and_chunks() {
        let (mut client, server) = pair();
        let mut conn = Conn::new(server, 10).unwrap();
        conn.write_stream_head(200, "OK", &[("Content-Type".into(), "text/event-stream".into())], false)
            .unwrap();
        conn.write_chunk(b"data: hi\n\n").unwrap();
        conn.finish_chunks().unwrap();
        conn.close();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Transfer-Encoding: chunked\r\n"));
        assert!(text.contains("A\r\ndata: hi\n\n\r\n0\r\n\r\n"), "got: {text:?}");
    }
}
