//! Shared strict HTTP/1.1 parsing and responses for the local board and the
//! service listener.

use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;

pub const MAX_HEADER: usize = 32 * 1024;

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub content_length: usize,
    prefix: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct HttpError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl HttpError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                out.push(high * 16 + low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn parse_query(raw: &str) -> Result<HashMap<String, String>, HttpError> {
    let mut query = HashMap::new();
    if raw.is_empty() {
        return Ok(query);
    }
    for pair in raw.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode(key).ok_or_else(|| HttpError::new(400, "bad_request", "Invalid query"))?;
        let value =
            decode(value).ok_or_else(|| HttpError::new(400, "bad_request", "Invalid query"))?;
        query.insert(key, value);
    }
    Ok(query)
}

/// Read and validate request headers without reading the body yet, so callers
/// can reject unauthorized or oversized requests before accepting payloads.
pub fn read_head(stream: &mut TcpStream) -> Result<Head, HttpError> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(at) = find_bytes(&buffer, b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > MAX_HEADER {
            return Err(HttpError::new(
                431,
                "headers_too_large",
                "Request headers are too large",
            ));
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|_| HttpError::new(408, "timeout", "Request timed out"))?;
        if read == 0 {
            return Err(HttpError::new(400, "bad_request", "Incomplete request"));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    if header_end > MAX_HEADER {
        return Err(HttpError::new(
            431,
            "headers_too_large",
            "Request headers are too large",
        ));
    }
    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpError::new(400, "bad_request", "Missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::new(400, "bad_request", "Malformed request line"));
    };
    if parts.next().is_some() || !(version == "HTTP/1.1" || version == "HTTP/1.0") {
        return Err(HttpError::new(400, "bad_request", "Malformed request line"));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::new(400, "bad_request", "Malformed header"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || headers.contains_key(&name) {
            return Err(HttpError::new(400, "bad_request", "Malformed header"));
        }
        headers.insert(name, value.trim().to_string());
    }
    if headers.contains_key("transfer-encoding") {
        return Err(HttpError::new(
            400,
            "bad_request",
            "Chunked requests are not supported",
        ));
    }
    let content_length = match headers.get("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| HttpError::new(400, "bad_request", "Invalid content length"))?,
        None => 0,
    };
    let (path, query) = match target.split_once('?') {
        Some((path, raw)) => (path.to_string(), parse_query(raw)?),
        None => (target.to_string(), HashMap::new()),
    };
    if !path.starts_with('/') {
        return Err(HttpError::new(400, "bad_request", "Invalid path"));
    }
    Ok(Head {
        method: method.to_string(),
        path,
        query,
        headers,
        content_length,
        prefix: buffer[header_end + 4..].to_vec(),
    })
}

pub fn read_body(
    stream: &mut TcpStream,
    head: Head,
    max_body: usize,
) -> Result<Request, HttpError> {
    if head.content_length > max_body {
        return Err(HttpError::new(
            413,
            "too_large",
            "Request body is too large",
        ));
    }
    let mut chunk = [0u8; 4096];
    let mut body = head.prefix;
    if body.len() > max_body {
        return Err(HttpError::new(
            413,
            "too_large",
            "Request body is too large",
        ));
    }
    while body.len() < head.content_length {
        let read = stream
            .read(&mut chunk)
            .map_err(|_| HttpError::new(408, "timeout", "Request timed out"))?;
        if read == 0 {
            return Err(HttpError::new(400, "bad_request", "Incomplete body"));
        }
        body.extend_from_slice(&chunk[..read]);
        if body.len() > max_body {
            return Err(HttpError::new(
                413,
                "too_large",
                "Request body is too large",
            ));
        }
    }
    body.truncate(head.content_length);
    Ok(Request {
        method: head.method,
        path: head.path,
        query: head.query,
        headers: head.headers,
        body,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        423 => "Locked",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

pub fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n",
        reason(status),
        body.len()
    );
    for (name, value) in extra {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

pub fn send_json(
    stream: &mut TcpStream,
    status: u16,
    value: &Value,
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    respond(
        stream,
        status,
        "application/json; charset=utf-8",
        &body,
        extra,
    )
}

pub fn send_json_error(
    stream: &mut TcpStream,
    error: &HttpError,
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    send_json(
        stream,
        error.status,
        &serde_json::json!({"error": error.code, "message": error.message}),
        extra,
    )
}

pub fn send_http_error(stream: &mut TcpStream, error: HttpError) -> std::io::Result<()> {
    send_json_error(stream, &error, &[])
}
