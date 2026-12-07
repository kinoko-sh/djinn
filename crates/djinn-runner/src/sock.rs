//! Minimal pure-std HTTP/1.1 client over Alakir's per-allocation Unix socket (`ALAKIR_SOCK`).

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use base64::Engine as _;
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct AlakirSock {
    path: PathBuf,
}

#[derive(Debug)]
pub struct SockResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct CasPutResponse {
    digest: String,
}

#[derive(Debug, Deserialize)]
struct DoCallResponse {
    payload_b64: String,
}

impl AlakirSock {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn from_env() -> io::Result<Self> {
        let p = std::env::var("ALAKIR_SOCK")
            .map_err(|_| io::Error::other("ALAKIR_SOCK env var not set"))?;
        Ok(Self::new(p))
    }

    pub fn cas_get(&self, digest: &str) -> io::Result<Vec<u8>> {
        let path = format!("/v1/cas/{}", percent_encode(digest));
        let resp = self.request("GET", &path, None, &[])?;
        if resp.status != 200 {
            return Err(io::Error::other(format!(
                "ALAKIR_SOCK GET {path} failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }
        Ok(resp.body)
    }

    pub fn cas_put(&self, bytes: &[u8]) -> io::Result<String> {
        let resp = self.request("POST", "/v1/cas", Some("application/octet-stream"), bytes)?;
        if resp.status != 200 {
            return Err(io::Error::other(format!(
                "ALAKIR_SOCK POST /v1/cas failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }
        let parsed: CasPutResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| io::Error::other(format!("decode cas put response: {e}")))?;
        Ok(parsed.digest)
    }

    pub fn cast_do(&self, worker: &str, class: &str, id: &str, payload: &[u8]) -> io::Result<()> {
        let path = format!(
            "/v1/do/{}/{}/{}/cast",
            percent_encode(worker),
            percent_encode(class),
            percent_encode(id),
        );
        let body = serde_json::to_vec(&serde_json::json!({
            "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
        }))
        .map_err(|e| io::Error::other(format!("encode cast body: {e}")))?;

        let resp = self.request("POST", &path, Some("application/json"), &body)?;
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::other(format!(
                "ALAKIR_SOCK POST {path} failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }
        Ok(())
    }

    pub fn call_do(
        &self,
        worker: &str,
        class: &str,
        id: &str,
        payload: &[u8],
        timeout_ms: u64,
    ) -> io::Result<Vec<u8>> {
        let path = format!(
            "/v1/do/{}/{}/{}/call",
            percent_encode(worker),
            percent_encode(class),
            percent_encode(id),
        );
        let body = serde_json::to_vec(&serde_json::json!({
            "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
            "timeout_ms": timeout_ms,
        }))
        .map_err(|e| io::Error::other(format!("encode call body: {e}")))?;

        let resp = self.request("POST", &path, Some("application/json"), &body)?;
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::other(format!(
                "ALAKIR_SOCK POST {path} failed ({}): {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            )));
        }
        let parsed: DoCallResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| io::Error::other(format!("decode DoCallResponse: {e}")))?;
        base64::engine::general_purpose::STANDARD
            .decode(&parsed.payload_b64)
            .map_err(|e| io::Error::other(format!("decode payload_b64: {e}")))
    }

    pub fn lease_acquire(
        &self,
        name: &str,
        holder: &str,
        ttl_ms: u64,
    ) -> io::Result<serde_json::Value> {
        let body = serde_json::to_vec(&serde_json::json!({
            "name": name,
            "holder": holder,
            "ttl_ms": ttl_ms,
        }))
        .map_err(|e| io::Error::other(e.to_string()))?;
        let resp = self.request(
            "POST",
            "/v1/leases/acquire",
            Some("application/json"),
            &body,
        )?;
        let val = serde_json::from_slice(&resp.body)
            .unwrap_or_else(|_| serde_json::json!({ "status": resp.status, "raw": String::from_utf8_lossy(&resp.body) }));
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::other(format!(
                "lease acquire failed ({}): {val}",
                resp.status
            )));
        }
        Ok(val)
    }

    pub fn lease_release(
        &self,
        name: &str,
        holder: &str,
        fence_token: u64,
    ) -> io::Result<serde_json::Value> {
        let body = serde_json::to_vec(&serde_json::json!({
            "name": name,
            "holder": holder,
            "fence_token": fence_token,
        }))
        .map_err(|e| io::Error::other(e.to_string()))?;
        let resp = self.request(
            "POST",
            "/v1/leases/release",
            Some("application/json"),
            &body,
        )?;
        let val = serde_json::from_slice(&resp.body)
            .unwrap_or_else(|_| serde_json::json!({ "status": resp.status, "raw": String::from_utf8_lossy(&resp.body) }));
        if !(200..300).contains(&resp.status) {
            return Err(io::Error::other(format!(
                "lease release failed ({}): {val}",
                resp.status
            )));
        }
        Ok(val)
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> io::Result<SockResponse> {
        let mut stream = UnixStream::connect(&self.path)?;
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(ct) = content_type {
            head.push_str(&format!("Content-Type: {ct}\r\n"));
        }
        head.push_str("\r\n");

        let mut req_bytes = Vec::with_capacity(head.len() + body.len());
        req_bytes.extend_from_slice(head.as_bytes());
        req_bytes.extend_from_slice(body);
        stream.write_all(&req_bytes)?;
        stream.flush()?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        parse_http_response(&raw)
    }
}

fn parse_http_response(raw: &[u8]) -> io::Result<SockResponse> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::other("malformed HTTP response from ALAKIR_SOCK"))?;
    let header_str = String::from_utf8_lossy(&raw[..sep]);
    let status_line = header_str
        .lines()
        .next()
        .ok_or_else(|| io::Error::other("empty HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other(format!("invalid status line: {status_line}")))?;

    let is_chunked = header_str.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    });
    let raw_body = &raw[sep + 4..];
    let body = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };
    Ok(SockResponse { status, body })
}

fn decode_chunked(mut data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| io::Error::other("malformed chunked body"))?;
        let size_str = std::str::from_utf8(&data[..crlf])
            .map_err(|_| io::Error::other("invalid utf8 chunk size"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| io::Error::other(format!("invalid hex chunk size: {size_str}")))?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err(io::Error::other("truncated chunked body"));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;

    #[test]
    fn cas_and_cast_roundtrip_over_unix_socket() {
        let sock_path =
            std::env::temp_dir().join(format!("djinn-sock-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = conn.read(&mut tmp).unwrap();
                    if n == 0 {
                        break req_buf.len();
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head_str = String::from_utf8_lossy(&req_buf[..header_end]).into_owned();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while req_buf.len() < header_end + content_len {
                    let n = conn.read(&mut tmp).unwrap();
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let first_line = head_str.lines().next().unwrap_or("");
                let resp = if first_line.starts_with("POST /v1/cas ") {
                    let b = r#"{"digest":"sha256:deadbeef","len":5}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    )
                } else if first_line.starts_with("GET /v1/cas/sha256%3Adeadbeef ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                        .to_string()
                } else if first_line.starts_with("POST /v1/do/djinn/Session/C1%3A1.0/cast ") {
                    let b = r#"{"ok":true}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                };
                conn.write_all(resp.as_bytes()).unwrap();
            }
        });

        let client = AlakirSock::new(&sock_path);
        let digest = client.cas_put(b"hello").unwrap();
        assert_eq!(digest, "sha256:deadbeef");
        let got = client.cas_get(&digest).unwrap();
        assert_eq!(got, b"hello");
        client
            .cast_do("djinn", "Session", "C1:1.0", br#"{"ok":1}"#)
            .unwrap();

        handle.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }
}
