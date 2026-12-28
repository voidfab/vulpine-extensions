//! The network, as CPython 3.9 behaves: `urllib.request`
//! for the TTS server, Home Assistant and UPnP (errors as `URLError` /
//! `HTTPError` / raw socket errors, their `str()` text), the one-time URL
//! server (`http.server.ThreadingHTTPServer` + roomctl's `Handler`: HEAD, GET
//! with `Range`, 404 / 410, the streamed render), the Sonos websocket over TLS
//! and the SSDP socket. Python's exception classes are modelled as `PyErr`
//! (its `type(e).__name__`, module and `str(e)`).

use crate::best_effort::{joined, shut, SendAll, Told};
use crate::byte_range::parse_range;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- Python's exceptions

/// An exception: `type(e).__name__`, its module (empty for builtins) and `str(e)`.
#[derive(Debug, Clone)]
pub struct PyErr {
    pub name: String,
    pub module: &'static str,
    pub msg: String,
    /// `HTTPError`'s code and body (`error.code`, `error.read()`).
    pub http: Option<(u16, Vec<u8>)>,
}

impl PyErr {
    pub fn new(name: &str, msg: impl Into<String>) -> Self {
        PyErr {
            name: name.to_string(),
            module: "",
            msg: msg.into(),
            http: None,
        }
    }

    pub fn in_module(module: &'static str, name: &str, msg: impl Into<String>) -> Self {
        PyErr {
            module,
            ..PyErr::new(name, msg)
        }
    }

    /// `f"{type(error).__name__}: {error}"`.
    pub fn named(&self) -> String {
        format!("{}: {}", self.name, self.msg)
    }

    /// The traceback's last line.
    pub fn last_line(&self) -> String {
        let qual = if self.module.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.module, self.name)
        };
        if self.msg.is_empty() {
            qual
        } else {
            format!("{qual}: {}", self.msg)
        }
    }

    /// `isinstance(e, OSError)` (URLError and HTTPError are OSErrors).
    pub fn is_oserror(&self) -> bool {
        matches!(
            self.name.as_str(),
            "OSError"
                | "ConnectionError"
                | "ConnectionRefusedError"
                | "ConnectionResetError"
                | "ConnectionAbortedError"
                | "BrokenPipeError"
                | "FileNotFoundError"
                | "FileExistsError"
                | "PermissionError"
                | "IsADirectoryError"
                | "NotADirectoryError"
                | "TimeoutError"
                | "InterruptedError"
                | "BlockingIOError"
                | "ProcessLookupError"
                | "ChildProcessError"
                | "timeout"
                | "gaierror"
                | "URLError"
                | "HTTPError"
                | "RemoteDisconnected"
                | "SSLError"
                | "SSLEOFError"
        )
    }
}

/// `type(e).__name__` for an OSError's errno (PEP 3151's subclasses).
pub fn os_error_class(errno: Option<i32>) -> &'static str {
    match errno {
        Some(libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS) => "BlockingIOError",
        Some(libc::ECHILD) => "ChildProcessError",
        Some(libc::EPIPE | libc::ESHUTDOWN) => "BrokenPipeError",
        Some(libc::ECONNABORTED) => "ConnectionAbortedError",
        Some(libc::ECONNREFUSED) => "ConnectionRefusedError",
        Some(libc::ECONNRESET) => "ConnectionResetError",
        Some(libc::EEXIST) => "FileExistsError",
        Some(libc::ENOENT) => "FileNotFoundError",
        Some(libc::EISDIR) => "IsADirectoryError",
        Some(libc::ENOTDIR) => "NotADirectoryError",
        Some(libc::EINTR) => "InterruptedError",
        Some(libc::EACCES | libc::EPERM) => "PermissionError",
        Some(libc::ESRCH) => "ProcessLookupError",
        Some(libc::ETIMEDOUT) => "TimeoutError",
        _ => "OSError",
    }
}

pub fn strerror(errno: i32) -> String {
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    match text.rfind(" (os error ") {
        Some(at) => text[..at].to_string(),
        None => text,
    }
}

fn is_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// A socket error as Python raises it: `socket.timeout('timed out')` or the
/// errno's OSError subclass with `[Errno n] text`.
pub fn sock_err(err: &std::io::Error) -> PyErr {
    if is_timeout(err) {
        return PyErr::in_module("socket", "timeout", "timed out");
    }
    match err.raw_os_error() {
        Some(errno) => PyErr::new(
            os_error_class(Some(errno)),
            format!("[Errno {errno}] {}", strerror(errno)),
        ),
        None => PyErr::new("OSError", err.to_string()),
    }
}

/// `URLError(reason)`: `<urlopen error {reason}>`.
fn url_error(reason: &str) -> PyErr {
    PyErr::in_module(
        "urllib.error",
        "URLError",
        format!("<urlopen error {reason}>"),
    )
}

// ---------------------------------------------------------------- randomness

/// `n` bytes of the system's randomness, or the error: a clip's unguessable url is never made of zeros.
pub fn random_bytes(n: usize) -> Result<Vec<u8>, PyErr> {
    random_bytes_from("/dev/urandom", n)
}

pub(crate) fn random_bytes_from(source: &str, n: usize) -> Result<Vec<u8>, PyErr> {
    let mut out = vec![0u8; n];
    std::fs::File::open(source)
        .and_then(|mut f| f.read_exact(&mut out))
        .map_err(|e| sock_err(&e))?;
    Ok(out)
}

pub fn b64(data: &[u8], urlsafe: bool) -> String {
    let table: &[u8] = if urlsafe {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
    } else {
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
    };
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(table[((n >> (18 - 6 * k)) & 63) as usize] as char);
            } else if !urlsafe {
                out.push('=');
            }
        }
    }
    out
}

// ---------------------------------------------------------------- name resolution

/// `socket.getaddrinfo(host, port, 0, SOCK_STREAM)`, or `socket.gaierror`.
fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, PyErr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let Ok(c_host) = std::ffi::CString::new(host) else {
        return Err(PyErr::new("ValueError", "embedded null character"));
    };
    let c_port = std::ffi::CString::new(port.to_string()).unwrap_or_default();
    // SAFETY: plain getaddrinfo/gai_strerror/freeaddrinfo with owned C strings.
    unsafe {
        let mut hints: libc::addrinfo = std::mem::zeroed();
        hints.ai_socktype = libc::SOCK_STREAM;
        let mut res: *mut libc::addrinfo = std::ptr::null_mut();
        let rc = libc::getaddrinfo(c_host.as_ptr(), c_port.as_ptr(), &hints, &mut res);
        if rc != 0 {
            let text = std::ffi::CStr::from_ptr(libc::gai_strerror(rc))
                .to_string_lossy()
                .into_owned();
            return Err(PyErr::in_module(
                "socket",
                "gaierror",
                format!("[Errno {rc}] {text}"),
            ));
        }
        libc::freeaddrinfo(res);
    }
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .map_err(|e| sock_err(&e))
}

/// `socket.create_connection((host, port), timeout)`: every address in turn,
/// the last error raised.
pub fn create_connection(host: &str, port: u16, timeout: f64) -> Result<TcpStream, PyErr> {
    let addrs = resolve(host, port)?;
    let limit = secs(timeout);
    let mut last = PyErr::new("OSError", "getaddrinfo returns an empty list");
    for addr in addrs {
        let attempt = match limit {
            Some(d) => TcpStream::connect_timeout(&addr, d),
            None => TcpStream::connect(addr),
        };
        match attempt {
            Ok(stream) => {
                stream.set_read_timeout(limit).told("read timeout");
                stream.set_write_timeout(limit).told("write timeout");
                return Ok(stream);
            }
            Err(e) => last = sock_err(&e),
        }
    }
    Err(last)
}

fn secs(timeout: f64) -> Option<Duration> {
    crate::byte_range::safe_duration(timeout)
}

// ---------------------------------------------------------------- urllib.request

struct Target {
    host_header: String,
    host: String,
    port: u16,
    selector: String,
}

/// `urllib.request.Request(url)` and `http.client.HTTPConnection(host)`'s
/// parsing; `Err` is what urlopen raises before connecting.
fn parse_url(url: &str) -> Result<Target, PyErr> {
    if crate::byte_range::has_crlf_or_nul(url) || crate::byte_range::has_ws_or_ctrl(url) {
        return Err(PyErr::in_module(
            "http.client",
            "InvalidURL",
            "URL contains control characters",
        ));
    }
    let url = url.split('#').next().unwrap_or("");
    let scheme_end = url.find(':').filter(|&i| !url[..i].contains('/') && i > 0);
    let Some(i) = scheme_end else {
        return Err(PyErr::new(
            "ValueError",
            format!(
                "unknown url type: {}",
                crate::pyjson::repr_str(&crate::pyjson::str_of(url))
            ),
        ));
    };
    let scheme = url[..i].to_ascii_lowercase();
    let rest = &url[i + 1..];
    let (host_header, selector) = match rest.strip_prefix("//") {
        Some(after) => {
            let end = after.find(['/', '?']).unwrap_or(after.len());
            (after[..end].to_string(), after[end..].to_string())
        }
        None => (String::new(), rest.to_string()),
    };
    if scheme != "http" {
        return Err(url_error(&format!("unknown url type: {scheme}")));
    }
    if host_header.is_empty() {
        return Err(url_error("no host given"));
    }
    // http.client._get_hostport
    let hp = host_header
        .rsplit('@')
        .next()
        .unwrap_or(&host_header)
        .to_string();
    let colon = hp.rfind(':');
    let bracket = hp.rfind(']');
    let (host, port) = match colon {
        Some(c) if bracket.is_none_or(|b| c > b) => {
            let port_text = &hp[c + 1..];
            if port_text.is_empty() {
                (hp[..c].to_string(), 80)
            } else {
                match port_text.parse::<u16>() {
                    Ok(p) if port_text.bytes().all(|b| b.is_ascii_digit()) => {
                        (hp[..c].to_string(), p)
                    }
                    _ => {
                        return Err(PyErr::in_module(
                            "http.client",
                            "InvalidURL",
                            format!("nonnumeric port: '{port_text}'"),
                        ));
                    }
                }
            }
        }
        _ => (hp.clone(), 80),
    };
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host)
        .to_string();
    Ok(Target {
        host_header: hp,
        host,
        port,
        selector: if selector.is_empty() {
            "/".to_string()
        } else {
            selector
        },
    })
}

/// An open response: status, reason and the body reader.
pub struct Response {
    pub status: u16,
    pub reason: String,
    reader: BodyReader,
}

enum Framing {
    Length(usize),
    Chunked { left: usize, done: bool },
    Eof,
}

struct BodyReader {
    stream: TcpStream,
    buf: Vec<u8>,
    framing: Framing,
}

impl BodyReader {
    fn fill(&mut self) -> Result<bool, PyErr> {
        let mut chunk = [0u8; 65536];
        match self.stream.read(&mut chunk) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e) => Err(sock_err(&e)),
        }
    }

    fn line(&mut self) -> Result<Option<Vec<u8>>, PyErr> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                return Ok(Some(line));
            }
            if self.buf.len() >= crate::byte_range::MAX_HEADER_LINE {
                return Err(PyErr::in_module(
                    "http.client",
                    "LineTooLong",
                    "header line exceeds limit",
                ));
            }
            if !self.fill()? {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(&mut self.buf)));
            }
        }
    }

    fn raw(&mut self, n: usize) -> Result<Vec<u8>, PyErr> {
        while self.buf.len() < n {
            if !self.fill()? {
                break;
            }
        }
        let take = n.min(self.buf.len());
        Ok(self.buf.drain(..take).collect())
    }

    /// `response.read(amt)`: up to `amt` bytes (fewer only at the end).
    fn read(&mut self, amt: usize) -> Result<Vec<u8>, PyErr> {
        let mut out = Vec::new();
        while out.len() < amt {
            let want = amt - out.len();
            match &mut self.framing {
                Framing::Length(left) => {
                    let left_now = *left;
                    if left_now == 0 {
                        break;
                    }
                    let take = want.min(left_now);
                    let got = self.raw(take)?;
                    if got.is_empty() {
                        return Err(PyErr::in_module(
                            "http.client",
                            "IncompleteRead",
                            format!(
                                "IncompleteRead({} bytes read, {} more expected)",
                                out.len(),
                                left_now
                            ),
                        ));
                    }
                    if let Framing::Length(left) = &mut self.framing {
                        *left -= got.len();
                    }
                    out.extend(got);
                }
                Framing::Eof => {
                    let got = self.raw(want)?;
                    if got.is_empty() {
                        break;
                    }
                    out.extend(got);
                }
                Framing::Chunked { left, done } => {
                    if *done {
                        break;
                    }
                    if *left == 0 {
                        let line = self.line()?.unwrap_or_default();
                        let text = String::from_utf8_lossy(&line);
                        let size = text.split(';').next().unwrap_or("").trim();
                        let size = usize::from_str_radix(size, 16).map_err(|_not_hex| {
                            PyErr::in_module("http.client", "IncompleteRead", "invalid chunk size")
                        })?;
                        if size == 0 {
                            // trailers
                            let mut trailers = 0usize;
                            while let Some(l) = self.line()? {
                                if l == b"\r\n" || l == b"\n" {
                                    break;
                                }
                                trailers += 1;
                                if trailers > crate::byte_range::MAX_HEADERS {
                                    return Err(PyErr::in_module(
                                        "http.client",
                                        "HTTPException",
                                        "too many chunk trailers",
                                    ));
                                }
                            }
                            if let Framing::Chunked { done, .. } = &mut self.framing {
                                *done = true;
                            }
                            break;
                        }
                        if let Framing::Chunked { left, .. } = &mut self.framing {
                            *left = size;
                        }
                        continue;
                    }
                    let take = want.min(*left);
                    let got = self.raw(take)?;
                    if got.is_empty() {
                        break;
                    }
                    let n = got.len();
                    out.extend(got);
                    if let Framing::Chunked { left, .. } = &mut self.framing {
                        *left -= n;
                        if *left == 0 {
                            self.raw(2)?;
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn read_all(&mut self) -> Result<Vec<u8>, PyErr> {
        let mut out = Vec::new();
        while out.len() < crate::byte_range::MAX_HTTP_BODY {
            let want = (crate::byte_range::MAX_HTTP_BODY - out.len()).min(65536);
            let got = self.read(want)?;
            if got.is_empty() {
                return Ok(out);
            }
            out.extend(got);
        }
        Ok(out)
    }
}

impl Response {
    pub fn read(&mut self, amt: usize) -> Result<Vec<u8>, PyErr> {
        self.reader.read(amt)
    }

    pub fn read_all(&mut self) -> Result<Vec<u8>, PyErr> {
        self.reader.read_all()
    }

    /// The socket's read timeout from here on (the line stall bound once the speech's first audio came).
    pub fn set_read_timeout(&self, timeout: Duration) {
        self.reader
            .stream
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))
            .told("set the speech read timeout");
    }
}

/// `urllib.request.urlopen(Request(url, data, headers, method), timeout)`:
/// the 2xx response, or the exception urllib raises (`HTTPError` for any
/// other status, `URLError` for a failure while connecting or sending, the raw
/// socket / http.client error while reading the response).
pub fn urlopen_stream(
    url: &str,
    method: &str,
    headers: &[(&str, String)],
    data: Option<&[u8]>,
    timeout: f64,
) -> Result<Response, PyErr> {
    let target = parse_url(url)?;
    if method.is_empty()
        || crate::byte_range::has_ws_or_ctrl(method)
        || headers.iter().any(|(k, v)| {
            crate::byte_range::bad_header_name(k) || crate::byte_range::has_crlf_or_nul(v)
        })
    {
        return Err(PyErr::in_module(
            "http.client",
            "InvalidURL",
            "header or method contains control characters",
        ));
    }
    let mut stream = match create_connection(&target.host, target.port, timeout) {
        Ok(s) => s,
        Err(e) => {
            return Err(url_error(if e.name == "timeout" {
                "timed out"
            } else {
                &e.msg
            }));
        }
    };
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: identity\r\n",
        target.selector, target.host_header
    );
    if let Some(body) = data {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("User-Agent: roomctl\r\nConnection: close\r\n\r\n");
    let mut bytes: Vec<u8> = req.chars().map(|c| u32::from(c).min(255) as u8).collect();
    if let Some(body) = data {
        bytes.extend_from_slice(body);
    }
    if let Err(e) = stream.write_all(&bytes) {
        let pe = sock_err(&e);
        return Err(url_error(&pe.msg));
    }
    let mut reader = BodyReader {
        stream,
        buf: Vec::new(),
        framing: Framing::Eof,
    };
    let Some(status_line) = reader.line()? else {
        return Err(PyErr::in_module(
            "http.client",
            "RemoteDisconnected",
            "Remote end closed connection without response",
        ));
    };
    let text = String::from_utf8_lossy(&status_line);
    let text = text.trim_end_matches(['\r', '\n']);
    let mut parts = text.splitn(3, ' ');
    let _version = parts.next().unwrap_or("");
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| PyErr::in_module("http.client", "BadStatusLine", format!("{text:?}")))?;
    let reason = parts.next().unwrap_or("").trim().to_string();
    let mut length: Option<usize> = None;
    let mut chunked = false;
    let mut hdr_count = 0usize;
    while let Some(line) = reader.line()? {
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        hdr_count += 1;
        if hdr_count > crate::byte_range::MAX_HEADERS {
            return Err(PyErr::in_module(
                "http.client",
                "HTTPException",
                "too many headers",
            ));
        }
        let l = String::from_utf8_lossy(&line);
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                let parsed = v.parse::<usize>().map_err(|_not_a_number| {
                    PyErr::in_module("http.client", "HTTPException", "invalid Content-Length")
                })?;
                if length.is_some_and(|prev| prev != parsed) {
                    return Err(PyErr::in_module(
                        "http.client",
                        "HTTPException",
                        "conflicting Content-Length",
                    ));
                }
                length = Some(parsed);
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    reader.framing = if chunked {
        Framing::Chunked {
            left: 0,
            done: false,
        }
    } else if method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status) {
        Framing::Length(0)
    } else {
        match length {
            Some(n) => Framing::Length(n),
            None => Framing::Eof,
        }
    };
    let mut response = Response {
        status,
        reason,
        reader,
    };
    if !(200..300).contains(&status) {
        let body = response
            .read(crate::byte_range::MAX_ERROR_BODY)
            .unwrap_or_default();
        let mut e = PyErr::in_module(
            "urllib.error",
            "HTTPError",
            format!("HTTP Error {status}: {}", response.reason),
        );
        e.http = Some((status, body));
        return Err(e);
    }
    Ok(response)
}

/// `urlopen(...)` then `response.read()`: (status, body).
pub fn urlopen(
    url: &str,
    method: &str,
    headers: &[(&str, String)],
    data: Option<&[u8]>,
    timeout: f64,
) -> Result<(u16, Vec<u8>), PyErr> {
    let mut response = urlopen_stream(url, method, headers, data, timeout)?;
    let body = response.read_all()?;
    Ok((response.status, body))
}

// ---------------------------------------------------------------- the one-time URL server

/// Python's `round()` (ties to even) of a float, as an int.
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// One logged request (`Store.log`'s row: insertion-ordered fields + `t_ms`).
#[derive(Debug, Clone)]
pub struct Row {
    pub method: String,
    pub path: String,
    pub peer: String,
    pub ua: String,
    pub range: Option<String>,
    pub status: u16,
    /// Extra fields in insertion order: `bytes`, `stream`, `error`.
    pub bytes: Option<u64>,
    pub stream: Option<(bool, Option<String>)>,
    pub error: Option<String>,
    pub t_ms: f64,
}

/// A clip rendered while the player fetches it (`StreamJob`).
#[derive(Debug, Default)]
pub struct Job {
    pub text: String,
    pub voice: String,
    pub server: String,
    pub out_rate: i64,
    pub claimed_bytes: i64,
    /// The speech's lift (`speech_level`); None is its default.
    pub gain_db: Option<f64>,
    pub t_get: Option<f64>,
    pub t_first_pcm: Option<f64>,
    pub t_render_done: Option<f64>,
    pub pcm_bytes: i64,
    pub gets: i64,
    pub error: Option<String>,
    /// The speech roomctl opened before the player was told (render.rs `prefetch`).
    pub pending: Option<Pending>,
    /// `--mood`, asked of every speech request (render.rs `prefetch` keeps only a mood name).
    pub mood: Option<String>,
    /// Serve chunked with an open-ended WAV header (the shape a Voice PE plays from the
    /// satellite bridge's own streams) instead of a claimed Content-Length (the Sonos clip's).
    pub chunked: bool,
    /// PCM bytes held before the first body byte goes out (the bridge's stream lead), so a voice a little
    /// slower than real time does not starve the player at the start.
    pub lead_bytes: i64,
    /// When the first PCM byte went to the player.
    pub t_first_sent: Option<f64>,
}

/// The opened speech response and its first PCM block.
pub struct Pending {
    /// The server's response, or another room's render of the same request.
    pub response: crate::render_once::Speech,
    pub first: Vec<u8>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pending({} bytes)", self.first.len())
    }
}

enum Body {
    Bytes(Vec<u8>),
    Job(Arc<Mutex<Job>>),
}

struct Item {
    body: Body,
    created_ms: f64,
    complete_gets: i64,
}

#[derive(Default)]
struct StoreInner {
    items: Vec<(String, Item)>,
    requests: Vec<Row>,
    first_get_ms: Option<f64>,
    complete_get_ms: Option<f64>,
}

pub struct Store {
    ttl_s: f64,
    strict: bool,
    inner: Mutex<StoreInner>,
}

pub struct UrlServer {
    pub advertise: String,
    pub port: u16,
    store: Arc<Store>,
    stop: Arc<AtomicBool>,
    wake: SocketAddr,
    thread: Option<std::thread::JoinHandle<()>>,
}

const SERVER_HEADER: &str = "Server: BaseHTTP/0.6 roomctl\r\n";

fn phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        404 => "Not Found",
        410 => "Gone",
        501 => "Not Implemented",
        _ => "",
    }
}

fn head_lines(status: u16, headers: &[(&str, String)]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {}\r\n{SERVER_HEADER}", phrase(status));
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

impl UrlServer {
    /// `UrlServer(cfg)` after the config's values were read: bind, listen,
    /// serve in a thread.
    pub fn start(
        bind: &str,
        advertise: &str,
        port: u16,
        ttl_s: f64,
        strict: bool,
    ) -> Result<UrlServer, PyErr> {
        let addrs = if bind.is_empty() {
            vec![SocketAddr::from(([0, 0, 0, 0], port))]
        } else {
            resolve(bind, port)?
        };
        let Some(&addr) = addrs.first() else {
            return Err(PyErr::new("OSError", "getaddrinfo returns an empty list"));
        };
        let listener = TcpListener::bind(addr).map_err(|e| sock_err(&e))?;
        let local = listener.local_addr().map_err(|e| sock_err(&e))?;
        let wake = if local.ip().is_unspecified() {
            SocketAddr::new(std::net::IpAddr::from([127, 0, 0, 1]), local.port())
        } else {
            local
        };
        let store = Arc::new(Store {
            ttl_s,
            strict,
            inner: Mutex::new(StoreInner::default()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (store2, stop2) = (store.clone(), stop.clone());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(mut conn) = conn else { continue };
                if active.fetch_add(1, Ordering::SeqCst) >= crate::byte_range::MAX_SERVER_CONNS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    conn.send_all(&head_lines(503, &[("Content-Length", "0".to_string())]));
                    continue;
                }
                let (store, active) = (store2.clone(), active.clone());
                struct ConnSlot(Arc<std::sync::atomic::AtomicUsize>);
                impl Drop for ConnSlot {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let slot = ConnSlot(active);
                std::thread::spawn(move || {
                    let _slot = slot;
                    handle_conn(conn, &store);
                });
            }
        });
        Ok(UrlServer {
            advertise: advertise.to_string(),
            port: local.port(),
            store,
            stop,
            wake,
            thread: Some(thread),
        })
    }

    fn put(&self, path: String, body: Body) {
        let mut inner = self.store.inner.lock().expect("store lock");
        let item = Item {
            body,
            created_ms: crate::now_ms(),
            complete_gets: 0,
        };
        match inner.items.iter_mut().find(|(p, _)| *p == path) {
            Some(slot) => slot.1 = item,
            None => inner.items.push((path, item)),
        }
    }

    pub fn publish(&self, owner: &str, wav: Vec<u8>) -> Result<(String, String), PyErr> {
        let playback_id = crate::token_urlsafe(9)?;
        let path = format!("/tts/{}/{playback_id}.wav", quote(owner));
        self.put(path.clone(), Body::Bytes(wav));
        Ok((
            playback_id,
            format!("http://{}:{}{path}", self.advertise, self.port),
        ))
    }

    pub fn publish_stream(
        &self,
        owner: &str,
        job: Arc<Mutex<Job>>,
    ) -> Result<(String, String), PyErr> {
        let playback_id = crate::token_urlsafe(9)?;
        let path = format!("/tts/{}/{playback_id}.wav", quote(owner));
        self.put(path.clone(), Body::Job(job));
        Ok((
            playback_id,
            format!("http://{}:{}{path}", self.advertise, self.port),
        ))
    }

    pub fn close(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        TcpStream::connect_timeout(&self.wake, Duration::from_millis(500)).told("wake the server");
        if let Some(t) = self.thread.take() {
            joined(t);
        }
    }

    /// `fetch_first_get_ms`, `fetch_complete_ms` and the rows (each without
    /// `t_ms`, with `at_ms`).
    pub fn fetch_summary(&self, t_call: f64) -> (Option<i64>, Option<i64>, Vec<Row>) {
        let inner = self.store.inner.lock().expect("store lock");
        let first = inner
            .first_get_ms
            .filter(|v| *v != 0.0)
            .map(|v| py_round(v - t_call));
        let done = inner
            .complete_get_ms
            .filter(|v| *v != 0.0)
            .map(|v| py_round(v - t_call));
        let rows = inner
            .requests
            .iter()
            .map(|r| Row {
                t_ms: r.t_ms - t_call,
                ..r.clone()
            })
            .collect();
        (first, done, rows)
    }
}

/// `urllib.parse.quote(s)` (safe `/`, plus the always-safe `_.-~`).
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

enum Lookup {
    Missing(u16),
    Found,
}

impl Store {
    fn lookup(&self, inner: &StoreInner, path: &str) -> (Lookup, Option<usize>) {
        let Some(idx) = inner.items.iter().position(|(p, _)| p == path) else {
            return (Lookup::Missing(404), None);
        };
        let item = &inner.items[idx].1;
        if crate::now_ms() - item.created_ms > self.ttl_s * 1000.0 {
            return (Lookup::Missing(410), None);
        }
        if self.strict && item.complete_gets >= 1 {
            return (Lookup::Missing(410), None);
        }
        (Lookup::Found, Some(idx))
    }

    fn log(&self, mut row: Row) {
        let mut inner = self.inner.lock().expect("store lock");
        row.t_ms = crate::now_ms();
        if inner.requests.len() < crate::byte_range::MAX_STORE_REQUESTS {
            inner.requests.push(row);
        }
    }
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Request> {
    let lines = crate::byte_range::read_http_lines(stream, buf)?;
    let words: Vec<&str> = lines.first()?.split_whitespace().collect();
    if words.len() < 2 {
        return None;
    }
    let headers = lines[1..]
        .iter()
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    Some(Request {
        method: words[0].to_string(),
        path: words[1].to_string(),
        headers,
    })
}

fn handle_conn(mut stream: TcpStream, store: &Store) {
    let peer = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let mut buf = Vec::new();
    loop {
        let Some(req) = read_request(&mut stream, &mut buf) else {
            return;
        };
        let close = req
            .header("Connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let keep = match req.method.as_str() {
            "HEAD" => do_head(&mut stream, store, &req, &peer),
            "GET" => do_get(&mut stream, store, &req, &peer),
            _ => {
                let body = format!("Unsupported method ('{}')", req.method);
                let mut out = head_lines(
                    501,
                    &[
                        ("Content-Type", "text/html;charset=utf-8".to_string()),
                        ("Connection", "close".to_string()),
                        ("Content-Length", body.len().to_string()),
                    ],
                );
                out.extend(body.into_bytes());
                stream.send_all(&out);
                false
            }
        };
        if close || !keep {
            shut("close the connection", stream.shutdown(Shutdown::Both));
            return;
        }
    }
}

fn base_row(req: &Request, peer: &str, status: u16) -> Row {
    Row {
        method: req.method.clone(),
        path: req.path.clone(),
        peer: peer.to_string(),
        ua: req.header("User-Agent").unwrap_or_default(),
        range: req.header("Range"),
        status,
        bytes: None,
        stream: None,
        error: None,
        t_ms: 0.0,
    }
}

enum Got {
    Missing,
    Bytes(Row, usize, Vec<u8>),
    Job(Row, usize, Arc<Mutex<Job>>),
}

/// `Handler._common`: the item, or the 404 / 410 already answered.
fn common(stream: &mut TcpStream, store: &Store, req: &Request, peer: &str) -> Got {
    let inner = store.inner.lock().expect("store lock");
    let (found, idx) = store.lookup(&inner, &req.path);
    let missing = match (&found, idx) {
        (Lookup::Missing(status), _) => Some(*status),
        (Lookup::Found, None) => Some(404),
        (Lookup::Found, Some(_)) => None,
    };
    match (missing, idx) {
        (Some(status), _) => {
            drop(inner);
            let row = base_row(req, peer, status);
            store.log(row.clone());
            stream.send_all(&head_lines(status, &[("Content-Length", "0".to_string())]));
            Got::Missing
        }
        (None, None) => Got::Missing,
        (None, Some(i)) => {
            let row = base_row(req, peer, 200);
            match &inner.items[i].1.body {
                Body::Bytes(b) => Got::Bytes(row, i, b.clone()),
                Body::Job(j) => Got::Job(row, i, j.clone()),
            }
        }
    }
}

fn do_head(stream: &mut TcpStream, store: &Store, req: &Request, peer: &str) -> bool {
    match common(stream, store, req, peer) {
        Got::Missing => true,
        Got::Bytes(row, _, body) => {
            store.log(row);
            stream.send_all(&head_lines(
                200,
                &[
                    ("Content-Type", "audio/wav".to_string()),
                    ("Content-Length", body.len().to_string()),
                    ("Accept-Ranges", "bytes".to_string()),
                ],
            ));
            true
        }
        Got::Job(row, _, job) => {
            store.log(row);
            let (claimed, chunked) = {
                let j = job.lock().expect("job lock");
                (j.claimed_bytes, j.chunked)
            };
            let length = ("Content-Length", 44i64.saturating_add(claimed).to_string());
            let headers = if chunked {
                vec![("Content-Type", "audio/wav".to_string())]
            } else {
                vec![("Content-Type", "audio/wav".to_string()), length]
            };
            stream.send_all(&head_lines(200, &headers));
            true
        }
    }
}

fn do_get(stream: &mut TcpStream, store: &Store, req: &Request, peer: &str) -> bool {
    match common(stream, store, req, peer) {
        Got::Missing => true,
        Got::Job(mut row, idx, job) => {
            {
                let mut inner = store.inner.lock().expect("store lock");
                if inner.first_get_ms.is_none() {
                    inner.first_get_ms = Some(crate::now_ms());
                }
            }
            serve_stream(stream, &job);
            let (pcm, error) = {
                let j = job.lock().expect("job lock");
                (j.pcm_bytes, j.error.clone())
            };
            {
                let mut inner = store.inner.lock().expect("store lock");
                inner.items[idx].1.complete_gets += 1;
                if inner.complete_get_ms.is_none() {
                    inner.complete_get_ms = Some(crate::now_ms());
                }
            }
            row.bytes = Some(u64::try_from(44i64.saturating_add(pcm)).unwrap_or(0));
            row.stream = Some((true, error));
            store.log(row);
            false
        }
        Got::Bytes(mut row, idx, body) => {
            let (mut start, mut end, mut status) = (0usize, body.len() as i64 - 1, 200u16);
            if let Some(rng) = req.header("Range") {
                if rng.starts_with("bytes=") {
                    (start, end, status) = parse_range(&rng, body.len());
                }
            }
            let chunk: Vec<u8> = if end < start as i64 {
                Vec::new()
            } else {
                body[start.min(body.len())..usize::try_from(end + 1).unwrap_or(0).min(body.len())]
                    .to_vec()
            };
            {
                let mut inner = store.inner.lock().expect("store lock");
                if inner.first_get_ms.is_none() {
                    inner.first_get_ms = Some(crate::now_ms());
                }
            }
            let mut headers = vec![
                ("Content-Type", "audio/wav".to_string()),
                ("Content-Length", chunk.len().to_string()),
                ("Accept-Ranges", "bytes".to_string()),
            ];
            if status == 206 {
                headers.push((
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", body.len()),
                ));
            }
            let mut out = head_lines(status, &headers);
            out.extend_from_slice(&chunk);
            match stream.write_all(&out).and_then(|_| stream.flush()) {
                Ok(()) => {
                    row.bytes = Some(chunk.len() as u64);
                    if end == body.len() as i64 - 1 {
                        let mut inner = store.inner.lock().expect("store lock");
                        inner.items[idx].1.complete_gets += 1;
                        if inner.complete_get_ms.is_none() {
                            inner.complete_get_ms = Some(crate::now_ms());
                        }
                    }
                }
                Err(e) => {
                    row.error = Some(sock_err(&e).name);
                }
            }
            store.log(row);
            true
        }
    }
}

pub const TTS_RATE: i64 = 24_000;

/// `serve_stream(handler, job)`: headers now, the WAV header, then the
/// TTS server's PCM (upsampled 2x to 48 kHz) as it arrives; the claimed length
/// is never met, so the connection is shut down at the end.
fn serve_stream(stream: &mut TcpStream, job: &Arc<Mutex<Job>>) {
    let (text, voice, mood, server, out_rate, claimed, pending, gain, chunked, lead) = {
        let mut j = job.lock().expect("job lock");
        j.gets += 1;
        if j.gets > 1 {
            drop(j);
            stream.send_all(&head_lines(410, &[("Content-Length", "0".to_string())]));
            return;
        }
        j.t_get = Some(crate::now_ms());
        (
            j.text.clone(),
            j.voice.clone(),
            j.mood.clone(),
            j.server.clone(),
            j.out_rate,
            j.claimed_bytes,
            j.pending.take(),
            j.gain_db.unwrap_or(crate::speech_level::GAIN_DB),
            j.chunked,
            usize::try_from(j.lead_bytes).unwrap_or(0),
        )
    };
    let headers = if chunked {
        head_lines(
            200,
            &[
                ("Content-Type", "audio/wav".to_string()),
                ("Cache-Control", "no-store".to_string()),
                ("Transfer-Encoding", "chunked".to_string()),
            ],
        )
    } else {
        head_lines(
            200,
            &[
                ("Content-Type", "audio/wav".to_string()),
                ("Content-Length", (44 + claimed).to_string()),
            ],
        )
    };
    let claimed = if chunked {
        i64::from(u32::MAX)
    } else {
        claimed
    };
    let mut body = BodyOut {
        chunked,
        lead,
        held: Vec::new(),
        flowing: lead == 0,
    };
    if let Err(e) = stream.write_all(&headers) {
        job.lock().expect("job lock").error = Some(sock_err(&e).name);
    } else {
        let voice = crate::pyjson::Value::str(&voice);
        let result = (|| -> Result<(), PyErr> {
            let (mut response, mut first) = match pending {
                Some(p) => (p.response, Some(p.first)),
                None => (
                    crate::render::speech(&server, &text, &voice, mood.as_deref())?,
                    None,
                ),
            };
            body.send(stream, &crate::wav_header(claimed, out_rate), job, false)?;
            let mut carry: Vec<u8> = Vec::new();
            let upsample = out_rate == 2 * TTS_RATE;
            loop {
                let chunk = match first.take() {
                    Some(chunk) => chunk,
                    None => response.read(4800)?,
                };
                if chunk.is_empty() {
                    break;
                }
                {
                    let mut j = job.lock().expect("job lock");
                    if j.t_first_pcm.is_none() {
                        j.t_first_pcm = Some(crate::now_ms());
                    }
                }
                let mut all = std::mem::take(&mut carry);
                all.extend(chunk);
                let usable = all.len() - (all.len() % 2);
                carry = all[usable..].to_vec();
                let pcm = crate::speech_level::room_pcm(&all[..usable], gain, upsample);
                let mut j = job.lock().expect("job lock");
                j.pcm_bytes = j.pcm_bytes.saturating_add(pcm.len() as i64);
                drop(j);
                body.send(stream, &pcm, job, true)?;
            }
            job.lock().expect("job lock").t_render_done = Some(crate::now_ms());
            body.finish(stream, job)
        })();
        if let Err(e) = result {
            // serve_stream catches OSError (URLError / HTTPError among them);
            // anything else ended the Python handler the same way. A stalled voice is named.
            // Named before the body's end goes out: a player that acks the moment it has the end must not
            // have the receipt read a line cut short as one that played.
            job.lock().expect("job lock").error =
                Some(match crate::render_once::stall_reason(&e) {
                    Some(reason) => reason.to_string(),
                    None => e.name,
                });
            body.finish(stream, job)
                .map_err(|e| e.msg)
                .told("flush what the line had");
        }
    }
    shut("close the connection", stream.shutdown(Shutdown::Both));
}

/// The stream's body as it goes out: held until the lead is buffered, then written (as HTTP chunks when the
/// job is chunked).
struct BodyOut {
    chunked: bool,
    lead: usize,
    held: Vec<u8>,
    flowing: bool,
}

impl BodyOut {
    fn send(
        &mut self,
        stream: &mut TcpStream,
        bytes: &[u8],
        job: &Arc<Mutex<Job>>,
        pcm: bool,
    ) -> Result<(), PyErr> {
        self.held.extend_from_slice(bytes);
        if !self.flowing && (!pcm || self.held.len() < 44 + self.lead) {
            return Ok(());
        }
        self.flowing = true;
        self.flush(stream, job)
    }

    fn flush(&mut self, stream: &mut TcpStream, job: &Arc<Mutex<Job>>) -> Result<(), PyErr> {
        if self.held.is_empty() {
            return Ok(());
        }
        let out = std::mem::take(&mut self.held);
        let framed = if self.chunked {
            let mut f = format!("{:x}\r\n", out.len()).into_bytes();
            f.extend_from_slice(&out);
            f.extend_from_slice(b"\r\n");
            f
        } else {
            out
        };
        stream.write_all(&framed).map_err(|e| sock_err(&e))?;
        let mut j = job.lock().expect("job lock");
        if j.t_first_sent.is_none() && j.pcm_bytes > 0 {
            j.t_first_sent = Some(crate::now_ms());
        }
        Ok(())
    }

    /// Writes what the lead still held, and the chunked body's last chunk.
    fn finish(&mut self, stream: &mut TcpStream, job: &Arc<Mutex<Job>>) -> Result<(), PyErr> {
        self.flush(stream, job)?;
        if self.chunked {
            self.chunked = false;
            stream.write_all(b"0\r\n\r\n").map_err(|e| sock_err(&e))?;
        }
        Ok(())
    }
}

#[path = "net_ws.rs"]
mod net_ws;
pub use net_ws::{ssdp_round, TlsWebSocket};
