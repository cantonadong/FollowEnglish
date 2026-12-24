//! Minimal HTTP/1.1 server for the local player page. Loopback only.

use crate::{jobs, store::app_dir};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const MAX_HEAD: u64 = 32 * 1024;
const MAX_BODY: usize = 100 * 1024;

pub struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

pub enum Reply {
    Empty(u16),
    Json(u16, Value),
    File(PathBuf),
}

impl Reply {
    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Reply::Json(status, json!({ "error": message.into() }))
    }
}

pub fn serve(listener: TcpListener) {
    for stream in listener.incoming().flatten() {
        // A paused video keeps its connection blocked, so each one gets a small thread.
        let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || connection(stream));
    }
}

fn connection(stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let Ok(reading) = stream.try_clone() else { return };
    let mut reader = BufReader::with_capacity(8 * 1024, reading);
    let mut stream = stream;
    loop {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let request = match read_request(&mut reader) {
            Ok(Some(request)) => request,
            Ok(None) => return,
            Err(status) => {
                let _ = head(&mut stream, status, &[("Content-Length", "0".into()), ("Connection", "close".into())]);
                return;
            }
        };
        let keep = !request.header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let reply = route(&request, &stream);
        if send(&mut stream, &request, reply).is_err() || !keep {
            return;
        }
    }
}

/// `None` means the peer closed or went idle between requests.
fn read_request(reader: &mut impl BufRead) -> Result<Option<Request>, u16> {
    let mut limited = reader.take(MAX_HEAD);
    let mut line = String::new();
    if !matches!(limited.read_line(&mut line), Ok(n) if n > 0) {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Err(400) };
    let (method, target) = (method.to_string(), target.to_string());
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if !matches!(limited.read_line(&mut line), Ok(n) if n > 0) || !line.ends_with('\n') {
            return Err(400);
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut request = Request {
        path: decode_path(target.split(['?', '#']).next().unwrap_or("")).ok_or(400u16)?,
        method,
        headers,
        body: Vec::new(),
    };
    if request.header("transfer-encoding").is_some() {
        return Err(411);
    }
    if let Some(length) = request.header("content-length") {
        let length: usize = length.parse().map_err(|_| 400u16)?;
        if length > MAX_BODY {
            return Err(413);
        }
        request.body = vec![0; length];
        limited.into_inner().read_exact(&mut request.body).map_err(|_| 400u16)?;
    }
    Ok(Some(request))
}

fn decode_path(path: &str) -> Option<String> {
    let mut out = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

fn route(request: &Request, stream: &TcpStream) -> Reply {
    // Reject other host names so a remote page cannot reach the API through DNS rebinding.
    let local = |host: &&str| matches!(host.split(':').next(), Some("localhost" | "127.0.0.1"));
    let Some(host) = request.header("host").filter(local) else {
        return Reply::Empty(403);
    };
    let segments: Vec<&str> = request.path.split('/').filter(|s| !s.is_empty()).collect();
    let method = request.method.as_str();
    if segments.first() == Some(&"api") {
        let origin = request.header("origin");
        if origin.is_some_and(|o| o != format!("http://{host}")) {
            return Reply::Empty(403);
        }
        // JSON bodies force a CORS preflight, which this server never grants.
        let is_json = request.header("content-type").is_some_and(|t| t.starts_with("application/json"));
        if method != "GET" && !is_json {
            return Reply::Empty(403);
        }
        let body = || serde_json::from_slice::<Value>(&request.body).unwrap_or(Value::Null);
        return match (method, &segments[1..]) {
            ("GET", ["health"]) => Reply::Json(200, json!({ "ok": true })),
            ("POST", ["open-local"]) if origin.is_some() => jobs::open_local(|| disconnected(stream)),
            ("POST", ["open-local"]) => Reply::Empty(403),
            ("GET", ["jobs", id]) => jobs::status(id),
            ("GET", ["jobs", id, "subtitles"]) => jobs::subtitles(id),
            ("POST", ["jobs", id, "subtitle-source"]) => jobs::select_source(id, body()["source"].as_str().unwrap_or("")),
            ("PATCH", ["jobs", id, "subtitles", index]) => {
                jobs::edit(id, index.parse().ok(), body()["text"].as_str().unwrap_or("").trim())
            }
            _ => Reply::error(404, "接口不存在"),
        };
    }
    if !matches!(method, "GET" | "HEAD") {
        return Reply::Empty(405);
    }
    if let ["media", id, name] = segments[..] {
        return jobs::media_file(id, name).map_or(Reply::Empty(404), Reply::File);
    }
    let dist = app_dir().join("frontend").join("dist");
    let relative = Path::new(request.path.trim_start_matches('/'));
    let safe = !request.path.contains([':', '\\']) && relative.components().all(|c| matches!(c, Component::Normal(_)));
    let file = dist.join(relative);
    if safe && !segments.is_empty() && file.is_file() {
        return Reply::File(file);
    }
    Reply::File(dist.join("index.html")) // client-side routes
}

/// The request was fully read, so a readable end-of-stream means the page went away.
fn disconnected(stream: &TcpStream) -> bool {
    let _ = stream.set_nonblocking(true);
    let peeked = stream.peek(&mut [0]);
    let _ = stream.set_nonblocking(false);
    match peeked {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

fn head(stream: &mut TcpStream, status: u16, headers: &[(&str, String)]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        304 => "Not Modified",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        416 => "Range Not Satisfiable",
        _ => "Status",
    };
    let mut text = format!("HTTP/1.1 {status} {reason}\r\nX-Content-Type-Options: nosniff\r\n");
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    stream.write_all(text.as_bytes())
}

fn send(stream: &mut TcpStream, request: &Request, reply: Reply) -> std::io::Result<()> {
    match reply {
        Reply::Empty(204) => head(stream, 204, &[]),
        Reply::Empty(status) => head(stream, status, &[("Content-Length", "0".into())]),
        Reply::Json(status, value) => {
            let body = value.to_string();
            head(stream, status, &[
                ("Content-Type", "application/json; charset=utf-8".into()),
                ("Cache-Control", "no-store".into()),
                ("Content-Length", body.len().to_string()),
            ])?;
            stream.write_all(body.as_bytes())
        }
        Reply::File(path) => send_file(stream, request, &path),
    }
}

fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn send_file(stream: &mut TcpStream, request: &Request, path: &Path) -> std::io::Result<()> {
    let Ok(mut file) = File::open(path) else {
        return head(stream, 404, &[("Content-Length", "0".into())]);
    };
    let meta = file.metadata()?;
    let size = meta.len();
    let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let etag = format!("\"{size:x}-{modified:x}\"");
    let mut headers = vec![
        ("ETag", etag.clone()),
        ("Cache-Control", "public, max-age=0".to_string()),
        ("Accept-Ranges", "bytes".to_string()),
    ];
    if request.header("if-none-match") == Some(etag.as_str()) {
        return head(stream, 304, &headers);
    }
    let range = request
        .header("range")
        .filter(|_| request.header("if-range").is_none_or(|v| v == etag))
        .and_then(|value| parse_range(value, size));
    let (status, start, length) = match range {
        None => (200, 0, size),
        Some(Some((start, end))) => {
            headers.push(("Content-Range", format!("bytes {start}-{end}/{size}")));
            (206, start, end - start + 1)
        }
        Some(None) => {
            headers.push(("Content-Range", format!("bytes */{size}")));
            headers.push(("Content-Length", "0".into()));
            return head(stream, 416, &headers);
        }
    };
    headers.push(("Content-Type", mime(path).into()));
    headers.push(("Content-Length", length.to_string()));
    head(stream, status, &headers)?;
    if request.method == "HEAD" {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut remaining = length;
    let mut buffer = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let want = buffer.len().min(remaining as usize);
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        stream.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

/// Outer `None`: ignore the header. Inner `None`: not satisfiable.
fn parse_range(value: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    let (start, end) = if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        if suffix == 0 {
            return Some(None);
        }
        (size.saturating_sub(suffix), size.saturating_sub(1))
    } else {
        let start: u64 = start.parse().ok()?;
        let last = size.saturating_sub(1);
        let end = if end.is_empty() { last } else { end.parse::<u64>().ok()?.min(last) };
        (start, end)
    };
    Some((start < size && start <= end).then_some((start, end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 10), Some(Some((0, 9))));
        assert_eq!(parse_range("bytes=2-4", 10), Some(Some((2, 4))));
        assert_eq!(parse_range("bytes=5-99", 10), Some(Some((5, 9))));
        assert_eq!(parse_range("bytes=-3", 10), Some(Some((7, 9))));
        assert_eq!(parse_range("bytes=10-", 10), Some(None));
        assert_eq!(parse_range("bytes=0-", 0), Some(None));
        assert_eq!(parse_range("bytes=0-1,3-4", 10), None);
        assert_eq!(parse_range("items=0-1", 10), None);
    }

    #[test]
    fn paths() {
        assert_eq!(decode_path("/a%20b"), Some("/a b".into()));
        assert_eq!(decode_path("/%zz"), None);
        assert_eq!(decode_path("/%2"), None);
    }
}
