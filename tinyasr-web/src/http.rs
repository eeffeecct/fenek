use std::fs::File;
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use crate::json::JsonValue;

pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub raw_target: String,
    pub path: String,
    pub query_raw: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub content_length: Option<u64>,
    pub expect_100_continue: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn query_param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub enum HttpReadError {
    Eof,
    Timeout,
    HeaderTooLarge,
    BadRequest(String),
    Io(io::Error),
}

impl std::fmt::Display for HttpReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpReadError::Eof => write!(f, "connection closed before request"),
            HttpReadError::Timeout => write!(f, "timed out reading HTTP headers"),
            HttpReadError::HeaderTooLarge => write!(f, "HTTP headers exceed limit"),
            HttpReadError::BadRequest(msg) => write!(f, "bad HTTP request: {msg}"),
            HttpReadError::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for HttpReadError {}

pub fn is_benign_disconnect(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
    )
}

/// Reads and parses HTTP/1.1 request line + headers from `stream`.
/// Returns `(Request, leftover_body_bytes)` so any bytes read past `\r\n\r\n`
/// are preserved for subsequent body readers.
/// Immediately writes `HTTP/1.1 100 Continue\r\n\r\n` if `Expect: 100-continue` is present.
pub fn read_request(stream: &mut TcpStream) -> Result<(Request, Vec<u8>), HttpReadError> {
    let _ = stream.set_read_timeout(Some(HEADER_READ_TIMEOUT));

    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(HttpReadError::HeaderTooLarge);
        }
        match stream.read(&mut tmp) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(HttpReadError::Eof);
                }
                return Err(HttpReadError::BadRequest(
                    "unexpected EOF while reading headers".to_string(),
                ));
            }
            Ok(n) => {
                if buf.len() + n > MAX_HEADER_BYTES {
                    return Err(HttpReadError::HeaderTooLarge);
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => {
                return Err(HttpReadError::Timeout);
            }
            Err(e) => return Err(HttpReadError::Io(e)),
        }
    };

    let _ = stream.set_read_timeout(None);

    let head_bytes = &buf[..header_end];
    let leftover = buf[header_end + 4..].to_vec();
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| HttpReadError::BadRequest("headers are not valid UTF-8".to_string()))?;

    let req = parse_request_head(head_str)?;

    if req.expect_100_continue {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(HttpReadError::Io)?;
        stream.flush().map_err(HttpReadError::Io)?;
    }

    Ok((req, leftover))
}

pub fn parse_request_head(head: &str) -> Result<Request, HttpReadError> {
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("empty request".to_string()))?;

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing HTTP method".to_string()))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing request target".to_string()))?
        .to_string();
    let version = parts
        .next()
        .ok_or_else(|| HttpReadError::BadRequest("missing HTTP version".to_string()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(HttpReadError::BadRequest(format!(
            "unsupported HTTP version: {version}"
        )));
    }
    if parts.next().is_some() {
        return Err(HttpReadError::BadRequest(
            "malformed request line".to_string(),
        ));
    }

    let (raw_path, query_raw) = match raw_target.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (raw_target.as_str(), String::new()),
    };
    let path = percent_decode_path(raw_path)
        .map_err(|e| HttpReadError::BadRequest(format!("invalid path encoding: {e}")))?;
    let query = parse_query(&query_raw);

    let mut headers = Vec::new();
    let mut content_length = None;
    let mut expect_100_continue = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, val) = line
            .split_once(':')
            .ok_or_else(|| HttpReadError::BadRequest(format!("malformed header line: {line}")))?;
        let name_trimmed = name.trim();
        if name_trimmed.is_empty() || name_trimmed.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return Err(HttpReadError::BadRequest(format!(
                "invalid header name: {name_trimmed}"
            )));
        }
        let val_trimmed = val.trim().to_string();

        if name_trimmed.eq_ignore_ascii_case("content-length") {
            let parsed = val_trimmed.parse::<u64>().map_err(|_| {
                HttpReadError::BadRequest(format!("invalid Content-Length: {val_trimmed}"))
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpReadError::BadRequest(
                    "conflicting Content-Length headers".to_string(),
                ));
            }
            content_length = Some(parsed);
        } else if name_trimmed.eq_ignore_ascii_case("expect")
            && val_trimmed.eq_ignore_ascii_case("100-continue")
        {
            expect_100_continue = true;
        }

        headers.push((name_trimmed.to_string(), val_trimmed));
    }

    Ok(Request {
        method,
        raw_target,
        path,
        query_raw,
        query,
        headers,
        content_length,
        expect_100_continue,
    })
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[derive(Debug)]
pub enum BodyReadError {
    TooLarge { limit: usize, actual: u64 },
    UnexpectedEof,
    Io(io::Error),
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyReadError::TooLarge { limit, actual } => {
                write!(f, "request body ({actual} B) exceeds limit ({limit} B)")
            }
            BodyReadError::UnexpectedEof => write!(f, "unexpected EOF while reading request body"),
            BodyReadError::Io(e) => write!(f, "I/O error reading request body: {e}"),
        }
    }
}

impl std::error::Error for BodyReadError {}

/// Reads a bounded request body (e.g. JSON payload) into memory using `Content-Length`.
pub fn read_body_bytes(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
    content_length: Option<u64>,
    max_bytes: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let total = content_length.unwrap_or(0);
    if total > max_bytes as u64 {
        return Err(BodyReadError::TooLarge {
            limit: max_bytes,
            actual: total,
        });
    }
    let target_len = total as usize;
    let mut out = Vec::with_capacity(target_len);

    if !leftover.is_empty() {
        let take = leftover.len().min(target_len);
        out.extend_from_slice(&leftover[..take]);
        leftover.drain(..take);
    }

    while out.len() < target_len {
        let remaining = target_len - out.len();
        let mut buf = vec![0u8; remaining.min(STREAM_CHUNK_BYTES)];
        match stream.read(&mut buf) {
            Ok(0) => return Err(BodyReadError::UnexpectedEof),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => return Err(BodyReadError::Io(e)),
        }
    }
    Ok(out)
}

/// Streams `content_length` bytes directly to `dest_path` in 64 KiB chunks.
pub fn stream_body_to_file(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
    content_length: u64,
    dest_path: &Path,
) -> Result<u64, BodyReadError> {
    let file = File::create(dest_path).map_err(BodyReadError::Io)?;
    let mut writer = BufWriter::with_capacity(STREAM_CHUNK_BYTES, file);
    let mut remaining = content_length;
    let mut written = 0u64;

    if !leftover.is_empty() && remaining > 0 {
        let take = leftover.len().min(remaining as usize);
        writer.write_all(&leftover[..take]).map_err(BodyReadError::Io)?;
        leftover.drain(..take);
        remaining -= take as u64;
        written += take as u64;
    }

    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => return Err(BodyReadError::UnexpectedEof),
            Ok(n) => {
                writer.write_all(&buf[..n]).map_err(BodyReadError::Io)?;
                remaining -= n as u64;
                written += n as u64;
            }
            Err(e) => return Err(BodyReadError::Io(e)),
        }
    }
    writer.flush().map_err(BodyReadError::Io)?;
    Ok(written)
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self::new(status)
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::bytes(status, "text/plain; charset=utf-8", body.into().into_bytes())
    }

    pub fn json(status: u16, json: impl Into<String>) -> Self {
        Self::bytes(
            status,
            "application/json; charset=utf-8",
            json.into().into_bytes(),
        )
    }

    pub fn json_value(status: u16, val: &JsonValue) -> Self {
        Self::json(status, val.to_compact_string())
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self::new(status)
            .with_header("Content-Type", content_type)
            .with_body(body)
    }

    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(&name));
        self.headers.push((name, value));
        self
    }

    pub fn with_content_disposition_attachment(self, filename: &str) -> Self {
        let ascii_fallback: String = filename
            .chars()
            .map(|c| {
                if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';') {
                    c
                } else if c == ' ' {
                    ' '
                } else {
                    '_'
                }
            })
            .collect();
        let ascii_fallback = if ascii_fallback.trim().is_empty() {
            "download".to_string()
        } else {
            ascii_fallback
        };
        let encoded_utf8 = percent_encode_utf8(filename);
        let value = format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded_utf8}");
        self.with_header("Content-Disposition", value)
    }

    pub fn write_to(&self, stream: &mut TcpStream) -> io::Result<()> {
        let reason = status_reason(self.status);
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason);
        let mut has_connection = false;
        let mut has_length = false;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("connection") {
                has_connection = true;
            }
            if k.eq_ignore_ascii_case("content-length") {
                has_length = true;
            }
            head.push_str(k);
            head.push_str(": ");
            head.push_str(v);
            head.push_str("\r\n");
        }
        if !has_length {
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        if !has_connection {
            head.push_str("Connection: close\r\n");
        }
        head.push_str("\r\n");

        stream.write_all(head.as_bytes())?;
        if !self.body.is_empty() {
            stream.write_all(&self.body)?;
        }
        stream.flush()
    }

    pub fn write_ignoring_disconnect(&self, stream: &mut TcpStream) -> io::Result<()> {
        match self.write_to(stream) {
            Ok(()) => Ok(()),
            Err(e) if is_benign_disconnect(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

pub fn status_reason(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

pub struct SseWriter {
    stream: TcpStream,
}

impl SseWriter {
    pub fn start(mut stream: TcpStream) -> io::Result<Self> {
        let _ = stream.set_nodelay(true);
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream; charset=utf-8\r\n",
            "Cache-Control: no-cache\r\n",
            "Connection: close\r\n",
            "X-Accel-Buffering: no\r\n",
            "\r\n"
        );
        stream.write_all(head.as_bytes())?;
        stream.flush()?;
        Ok(Self { stream })
    }

    /// Sends one SSE event (`event: <name>\ndata: <single-line json>\n\n`).
    /// Returns `Ok(false)` when the client disconnected cleanly (`BrokenPipe`, etc.).
    pub fn send_event(&mut self, event: &str, data_json: &str) -> io::Result<bool> {
        let safe_event: String = event
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n'))
            .collect();
        let mut msg = String::with_capacity(safe_event.len() + data_json.len() + 24);
        msg.push_str("event: ");
        msg.push_str(&safe_event);
        msg.push('\n');
        for line in data_json.split('\n') {
            let clean = line.trim_end_matches('\r');
            msg.push_str("data: ");
            msg.push_str(clean);
            msg.push('\n');
        }
        msg.push('\n');

        match self.stream.write_all(msg.as_bytes()).and_then(|()| self.stream.flush()) {
            Ok(()) => Ok(true),
            Err(e) if is_benign_disconnect(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn send_comment(&mut self, comment: &str) -> io::Result<bool> {
        let clean: String = comment.chars().filter(|c| !matches!(c, '\r' | '\n')).collect();
        let payload = format!(": {clean}\n\n");
        match self
            .stream
            .write_all(payload.as_bytes())
            .and_then(|()| self.stream.flush())
        {
            Ok(()) => Ok(true),
            Err(e) if is_benign_disconnect(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub fn parse_query(query: &str) -> Vec<(String, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if let (Ok(dk), Ok(dv)) = (percent_decode_query(k), percent_decode_query(v)) {
            out.push((dk, dv));
        }
    }
    out
}

pub fn percent_decode_path(input: &str) -> Result<String, &'static str> {
    percent_decode_impl(input, false)
}

pub fn percent_decode_query(input: &str) -> Result<String, &'static str> {
    percent_decode_impl(input, true)
}

fn percent_decode_impl(input: &str, plus_as_space: bool) -> Result<String, &'static str> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("incomplete percent escape");
                }
                let hi = hex_val(bytes[i + 1]).ok_or("invalid hex digit")?;
                let lo = hex_val(bytes[i + 2]).ok_or("invalid hex digit")?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "decoded bytes are not valid UTF-8")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn percent_encode_utf8(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_char(b >> 4));
            out.push(hex_char(b & 0x0f));
        }
    }
    out
}

fn hex_char(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn query_and_percent_utf8_roundtrip() {
        let name = "Лекция 1 (финал).srt";
        let encoded = percent_encode_utf8(name);
        let decoded = percent_decode_query(&encoded).expect("decode utf8");
        assert_eq!(decoded, name);

        let params = parse_query(&format!("filename={encoded}&lang=auto&note=a+b"));
        assert_eq!(params.len(), 3);
        assert_eq!(params[0], ("filename".to_string(), name.to_string()));
        assert_eq!(params[1], ("lang".to_string(), "auto".to_string()));
        assert_eq!(params[2], ("note".to_string(), "a b".to_string()));
    }

    #[test]
    fn parse_headers_case_insensitive_and_expect_100() {
        let raw = concat!(
            "post /api/jobs?filename=%D0%B2%D0%B8%D0%B4%D0%B5%D0%BE.mp4&lang=ru HTTP/1.1\r\n",
            "Host: 127.0.0.1:8765\r\n",
            "cOnTeNt-LeNgTh: 1024\r\n",
            "Expect: 100-Continue\r\n",
            "Range: bytes=0-99"
        );
        let req = parse_request_head(raw).expect("parse head");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/jobs");
        assert_eq!(req.query_param("filename"), Some("видео.mp4"));
        assert_eq!(req.query_param("lang"), Some("ru"));
        assert_eq!(req.content_length, Some(1024));
        assert!(req.expect_100_continue);
        assert_eq!(req.header("RANGE"), Some("bytes=0-99"));
    }

    #[test]
    fn tcp_expect_100_continue_and_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let (req, mut leftover) = read_request(&mut stream).expect("read req");
            assert_eq!(req.method, "POST");
            assert!(req.expect_100_continue);
            let body = read_body_bytes(&mut stream, &mut leftover, req.content_length, 1024)
                .expect("read body");
            assert_eq!(body, b"hello world");

            let mut sse = SseWriter::start(stream).expect("start sse");
            assert!(sse.send_event("chunk", r#"{"ok":true}"#).expect("send sse"));
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(
                b"POST /api/jobs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\nExpect: 100-continue\r\n\r\n",
            )
            .expect("write headers");
        client.flush().expect("flush");

        let mut interim = [0u8; 25];
        client.read_exact(&mut interim).expect("read 100 continue");
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");

        client.write_all(b"hello world").expect("write body");
        client.flush().expect("flush body");

        let mut rest = String::new();
        client.read_to_string(&mut rest).expect("read sse");
        assert!(rest.contains("Content-Type: text/event-stream; charset=utf-8"));
        assert!(rest.contains("event: chunk\ndata: {\"ok\":true}\n\n"));

        server.join().expect("server thread");
    }

    #[test]
    fn content_disposition_includes_utf8_filename() {
        let resp = Response::text(200, "hi")
            .with_content_disposition_attachment("Лекция 01.srt");
        let disp = resp
            .headers
            .iter()
            .find(|(k, _)| k == "Content-Disposition")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(disp.contains("filename*=UTF-8''"));
        assert!(disp.contains("%D0%9B%D0%B5%D0%BA%D1%86%D0%B8%D1%8F"));
    }
}
