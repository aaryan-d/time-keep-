//! Minimal HTTP/1.1 client over a raw tokio TcpStream — enough for the agent's
//! two server calls (POST /api/v2/ingest, GET /api/v2/pause) without pulling in
//! a full HTTP stack. Plain HTTP only (the plan's server contract is http://).
//!
//! Request side: always sends `Connection: close` so the response can be read
//! to EOF. Response side: handles Content-Length, chunked transfer-encoding,
//! and read-to-EOF fallbacks.

use std::collections::HashMap;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Hard cap on response bodies (A8): every endpoint the agent calls answers tiny
/// JSON — a broken/hostile server claiming a huge body must not OOM the agent.
pub const MAX_BODY_BYTES: usize = 1024 * 1024; // 1 MB

/// A parsed HTTP response (status + body as UTF-8-lossy text).
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

/// Send one request and read the full response. `bearer` adds an
/// `Authorization: Bearer <token>` header; `body` sets Content-Type JSON +
/// Content-Length automatically. The CONNECT is inside the same timeout budget
/// (A8) — a blackholed address can't wedge the relay/poller outside it.
pub async fn request(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
    timeout: Duration,
) -> Result<Response, String> {
    let addr_str = format!("{host}:{port}");
    // A8: connect INSIDE the timeout — previously an unbounded SYN wait could
    // block the caller far past the intended leash.
    let connect = match tokio::time::timeout(timeout, TcpStream::connect((host, port))).await {
        Ok(r) => r.map_err(|e| format!("connect {addr_str}: {e}"))?,
        Err(_) => return Err(format!("connect {addr_str} timed out after {}s", timeout.as_secs())),
    };
    connect.set_nodelay(true).ok();

    let mut req = String::with_capacity(256 + body.map_or(0, |b| b.len()));
    req.push_str(&format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n"));
    if let Some(token) = bearer {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    if let Some(body) = body {
        req.push_str(body);
    }

    tokio::time::timeout(timeout, exchange(connect, &req))
        .await
        .map_err(|_| format!("request to {host}:{port}{path} timed out after {}s", timeout.as_secs()))?
}

async fn exchange(mut stream: TcpStream, req: &str) -> Result<Response, String> {
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write request: {e}"))?;
    stream.flush().await.map_err(|e| format!("flush request: {e}"))?;

    let mut reader = BufReader::new(stream);

    // Headers up to the blank line (bounded at 64 KB).
    let mut head = Vec::new();
    loop {
        if head.len() > 64 * 1024 {
            return Err("response headers too large".to_string());
        }
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.map_err(|e| format!("read response: {e}"))?;
        if n == 0 {
            return Err("connection closed before response headers".to_string());
        }
        head.extend_from_slice(line.as_bytes());
        if line == "\r\n" {
            break;
        }
    }

    let (status, headers) = parse_head(&head)?;

    // Body selection: Content-Length → exact read; chunked → decode; else EOF.
    // A8: every path is capped at MAX_BODY_BYTES — a hostile/buggy server can't
    // make the agent allocate unbounded memory.
    let body = if let Some(cl) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if cl > MAX_BODY_BYTES {
            return Err(format!("response body too large ({cl} bytes, cap {MAX_BODY_BYTES})"));
        }
        let mut buf = vec![0u8; cl];
        reader.read_exact(&mut buf).await.map_err(|e| format!("read body: {e}"))?;
        buf
    } else if headers.get("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
        let mut raw = Vec::new();
        // Cap the read itself (+1 so an oversized body is detectable, not truncated).
        (&mut reader).take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut raw).await.map_err(|e| format!("read body: {e}"))?;
        if raw.len() > MAX_BODY_BYTES {
            return Err(format!("response body too large (cap {MAX_BODY_BYTES})"));
        }
        decode_chunked(&raw)?.into_bytes()
    } else {
        let mut raw = Vec::new();
        (&mut reader).take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut raw).await.map_err(|e| format!("read body: {e}"))?;
        if raw.len() > MAX_BODY_BYTES {
            return Err(format!("response body too large (cap {MAX_BODY_BYTES})"));
        }
        raw
    };

    Ok(Response { status, body: String::from_utf8_lossy(&body).into_owned() })
}

/// Parse the header block into (status code, lowercase-keyed headers).
pub fn parse_head(head: &[u8]) -> Result<(u16, HashMap<String, String>), String> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.lines();

    let status_line = lines.next().ok_or_else(|| "empty response head".to_string())?;
    let mut parts = status_line.split_whitespace();
    let _version = parts.next(); // HTTP/1.x
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("malformed status line: '{status_line}'"))?;

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok((status, headers))
}

/// Decode an HTTP chunked-transfer body (size lines are hex; extensions after
/// ';' ignored; trailing CRLFs skipped).
pub fn decode_chunked(raw: &[u8]) -> Result<String, String> {
    let mut pos = 0usize;
    let mut out: Vec<u8> = Vec::new();

    loop {
        // Chunk size line.
        let line_end = find_crlf(raw, pos).ok_or_else(|| "chunked body: truncated size line".to_string())?;
        let size_text = String::from_utf8_lossy(&raw[pos..line_end]);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| format!("chunked body: bad chunk size '{size_text}'"))?;
        pos = line_end + 2;

        if size == 0 {
            break; // last chunk (trailers ignored)
        }
        if pos + size > raw.len() {
            return Err("chunked body: truncated chunk data".to_string());
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        // Trailing CRLF after chunk data.
        if pos + 2 <= raw.len() && &raw[pos..pos + 2] == b"\r\n" {
            pos += 2;
        }
    }

    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
    buf[from..]
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|i| from + i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_reads_status_and_headers() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n";
        let (status, headers) = parse_head(head).unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers.get("content-type").map(|s| s.as_str()), Some("application/json"));
        assert_eq!(headers.get("content-length").map(|s| s.as_str()), Some("17"));
    }

    #[test]
    fn parse_head_is_case_insensitive_on_names() {
        let head = b"HTTP/1.1 401 Unauthorized\r\nX-Api-Key: abc\r\n\r\n";
        let (status, headers) = parse_head(head).unwrap();
        assert_eq!(status, 401);
        assert_eq!(headers.get("x-api-key").map(|s| s.as_str()), Some("abc"));
    }

    #[test]
    fn parse_head_rejects_garbage() {
        assert!(parse_head(b"").is_err());
        assert!(parse_head(b"NOT-HTTP\r\n\r\n").is_err());
    }

    #[test]
    fn decode_chunked_single_and_multiple_chunks() {
        let raw = b"5\r\nhello\r\n7\r\n, world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), "hello, world");
    }

    #[test]
    fn decode_chunked_ignores_extensions_and_empty_body() {
        let raw = b"0\r\n\r\n";
        assert_eq!(decode_chunked(raw).unwrap(), "");
        let with_ext = b"3;foo=bar\r\nabc\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(with_ext).unwrap(), "abc");
    }

    #[test]
    fn decode_chunked_rejects_truncation() {
        assert!(decode_chunked(b"5\r\nab").is_err());
        assert!(decode_chunked(b"zz\r\n").is_err());
    }

    // -----------------------------------------------------------------------
    // §20.2 A8: body cap (no unbounded allocation from a hostile server)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn oversized_content_length_is_rejected_without_reading() {
        // A server claiming a body larger than the cap must be rejected — no huge
        // allocation, no read.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf); // request head — content irrelevant
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    MAX_BODY_BYTES + 1
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let err = request("GET", "127.0.0.1", port, "/x", None, None, Duration::from_secs(5))
            .await
            .expect_err("oversized body must be rejected");
        assert!(err.contains("too large"), "got: {err}");

        let _ = server.join();
    }

    #[tokio::test]
    async fn oversized_eof_body_is_rejected() {
        // No Content-Length + no chunked → read-to-EOF path; an oversized stream
        // must be capped and rejected, not buffered whole.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let chunk = vec![b'x'; 64 * 1024];
                for _ in 0..(MAX_BODY_BYTES / (64 * 1024) + 2) {
                    if stream.write_all(&chunk).is_err() {
                        break; // client stopped reading (cap hit) — done
                    }
                }
                let _ = stream.flush();
            }
        });

        let err = request("GET", "127.0.0.1", port, "/x", None, None, Duration::from_secs(10))
            .await
            .expect_err("oversized body must be rejected");
        assert!(err.contains("too large"), "got: {err}");

        let _ = server.join();
    }
}