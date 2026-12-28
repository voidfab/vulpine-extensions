//! The network, behaving as CPython 3.9's does: `urllib.request` for Home Assistant's REST half and
//! the station directory (errors as `URLError` / `HTTPError` / the raw `http.client` and socket errors, with their
//! `str()` text); the websocket client over the same sockets is [`crate::ws`]. Python's exception classes are modelled
//! as [`PyErr`]: its `type(e).__name__`, module and `str(e)`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub use crate::ws::WebSocket;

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

    /// `isinstance(e, OSError)` (URLError and HTTPError are OSErrors; so is PermissionError).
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
                | "timeout"
                | "gaierror"
                | "herror"
                | "URLError"
                | "HTTPError"
                | "RemoteDisconnected"
                | "SSLError"
                | "SSLCertVerificationError"
                | "SSLEOFError"
        )
    }

    /// `isinstance(e, ConnectionError)`.
    pub fn is_connection_error(&self) -> bool {
        matches!(
            self.name.as_str(),
            "ConnectionError"
                | "ConnectionRefusedError"
                | "ConnectionResetError"
                | "ConnectionAbortedError"
                | "BrokenPipeError"
                | "RemoteDisconnected"
        )
    }

    /// `isinstance(e, PermissionError)`.
    pub fn is_permission(&self) -> bool {
        self.name == "PermissionError"
    }

    /// `isinstance(e, ValueError)` (JSONDecodeError and UnicodeDecodeError are ValueErrors).
    pub fn is_value_error(&self) -> bool {
        matches!(
            self.name.as_str(),
            "ValueError" | "JSONDecodeError" | "UnicodeDecodeError" | "InvalidURL"
        )
    }
}

/// `type(e).__name__` for an OSError's errno (PEP 3151's subclasses).
pub fn os_error_class(errno: Option<i32>) -> &'static str {
    match errno {
        Some(libc::EAGAIN | libc::EALREADY | libc::EINPROGRESS) => "BlockingIOError",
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

/// An OS error as Python raises it: the errno's OSError subclass with `[Errno n] text`.
pub fn os_err(err: &std::io::Error) -> PyErr {
    match err.raw_os_error() {
        Some(errno) => PyErr::new(
            os_error_class(Some(errno)),
            format!("[Errno {errno}] {}", strerror(errno)),
        ),
        None => PyErr::new("OSError", err.to_string()),
    }
}

/// A file error with its filename, as `open()` raises it: `[Errno 2] No such file or directory: '<path>'`.
pub fn file_err(err: &std::io::Error, path: &str) -> PyErr {
    let mut e = os_err(err);
    e.msg = format!(
        "{}: {}",
        e.msg,
        crate::pyjson::repr_str(&crate::pyjson::str_of(path))
    );
    e
}

/// A socket error as Python raises it: `socket.timeout('timed out')` or the errno's OSError subclass.
pub fn sock_err(err: &std::io::Error) -> PyErr {
    if is_timeout(err) {
        return PyErr::in_module("socket", "timeout", "timed out");
    }
    os_err(err)
}

/// `URLError(reason)`: `<urlopen error {reason}>`.
fn url_error(reason: &str) -> PyErr {
    PyErr::in_module(
        "urllib.error",
        "URLError",
        format!("<urlopen error {reason}>"),
    )
}

/// `n` bytes of the system's randomness. A source that cannot be read is an error: a secret, a token or a mask is never
/// made of zeros.
pub fn random_bytes(n: usize) -> Result<Vec<u8>, PyErr> {
    random_bytes_from("/dev/urandom", n)
}

fn random_bytes_from(source: &str, n: usize) -> Result<Vec<u8>, PyErr> {
    let mut out = vec![0u8; n];
    std::fs::File::open(source)
        .and_then(|mut f| f.read_exact(&mut out))
        .map_err(|e| file_err(&e, source))?;
    Ok(out)
}

pub fn b64(data: &[u8]) -> String {
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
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
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Python's `repr(bytes)`.
pub fn repr_bytes(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from("b");
    out.push(quote);
    for &c in b {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            _ if char::from(c) == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7E => out.push(char::from(c)),
            _ => out.push_str(&format!("\\x{c:02x}")),
        }
    }
    out.push(quote);
    out
}

// ---------------------------------------------------------------- connecting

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

pub(crate) fn secs(timeout: f64) -> Option<Duration> {
    if timeout.is_finite() && timeout > 0.0 {
        Duration::try_from_secs_f64(timeout).ok()
    } else {
        None
    }
}

/// `socket.create_connection((host, port), timeout)`: every address in turn, the last error raised.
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
                crate::best_effort::note("set the read timeout", stream.set_read_timeout(limit));
                crate::best_effort::note("set the write timeout", stream.set_write_timeout(limit));
                return Ok(stream);
            }
            Err(e) => last = sock_err(&e),
        }
    }
    Err(last)
}

// ---------------------------------------------------------------- urllib.request

struct Target {
    tls: bool,
    host_header: String,
    host: String,
    port: u16,
    selector: String,
}

/// `urllib.request.Request(url)` and `http.client.HTTP(S)Connection(host)`'s parsing; `Err` is what urlopen raises
/// before connecting.
fn parse_url(url: &str) -> Result<Target, PyErr> {
    if crate::guard::has_crlf_or_nul(url) || crate::guard::has_ws_or_ctrl(url) {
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
    let tls = match scheme.as_str() {
        "http" => false,
        "https" => true,
        _ => return Err(url_error(&format!("unknown url type: {scheme}"))),
    };
    if host_header.is_empty() {
        return Err(url_error("no host given"));
    }
    let default_port = if tls { 443 } else { 80 };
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
                (hp[..c].to_string(), default_port)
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
                        ))
                    }
                }
            }
        }
        _ => (hp.clone(), default_port),
    };
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host)
        .to_string();
    Ok(Target {
        tls,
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

pub(crate) trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

struct Reader {
    stream: Box<dyn Stream>,
    buf: Vec<u8>,
}

impl Reader {
    fn fill(&mut self) -> Result<bool, PyErr> {
        let mut chunk = [0u8; 65536];
        match self.stream.read(&mut chunk) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(sock_err(&e)),
        }
    }

    fn line(&mut self) -> Result<Option<Vec<u8>>, PyErr> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                return Ok(Some(self.buf.drain(..=pos).collect()));
            }
            if self.buf.len() >= crate::guard::MAX_HTTP_HEADER_LINE {
                return Err(PyErr::in_module(
                    "http.client",
                    "LineTooLong",
                    "got more than 65536 bytes when reading header line",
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

    /// The body after the headers: `Content-Length`, chunked, or to EOF; at most `cap` bytes.
    fn body(&mut self, length: Option<usize>, chunked: bool, cap: usize) -> Result<Vec<u8>, PyErr> {
        if chunked {
            let mut out = Vec::new();
            let mut chunks = 0usize;
            loop {
                chunks += 1;
                if chunks > 65_536 {
                    return Err(PyErr::in_module(
                        "http.client",
                        "HTTPException",
                        "too many HTTP chunks",
                    ));
                }
                let line = self.line()?.unwrap_or_default();
                let text = String::from_utf8_lossy(&line);
                let size = text.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(size, 16).map_err(|_not_hex| {
                    PyErr::in_module("http.client", "IncompleteRead", "invalid chunk size")
                })?;
                if size == 0 {
                    return Ok(out);
                }
                let remaining = cap.saturating_sub(out.len());
                if remaining == 0 {
                    return Ok(out);
                }
                let want = size.min(remaining);
                out.extend(self.raw(want)?);
                if size > remaining || out.len() >= cap {
                    out.truncate(cap);
                    return Ok(out);
                }
                self.raw(2)?;
            }
        }
        match length {
            Some(n) => {
                let want = n.min(cap);
                let got = self.raw(want)?;
                if got.len() < want {
                    return Err(PyErr::in_module(
                        "http.client",
                        "IncompleteRead",
                        format!(
                            "IncompleteRead({} bytes read, {} more expected)",
                            got.len(),
                            n - got.len()
                        ),
                    ));
                }
                Ok(got)
            }
            None => {
                let mut out = Vec::new();
                while out.len() < cap && self.fill()? {
                    out.append(&mut self.buf);
                }
                out.append(&mut self.buf);
                out.truncate(cap);
                Ok(out)
            }
        }
    }
}

/// TLS as every client here speaks it: the system's trusted roots, and the certificate must name the host.
pub(crate) fn tls_connector() -> Result<native_tls::TlsConnector, PyErr> {
    native_tls::TlsConnector::new().map_err(|e| url_error(&format!("[SSL] {e}")))
}

pub(crate) fn tls_wrap(
    connector: &native_tls::TlsConnector,
    host: &str,
    raw: TcpStream,
) -> Result<Box<dyn Stream>, PyErr> {
    match connector.connect(host, raw) {
        Ok(s) => Ok(Box::new(s)),
        Err(native_tls::HandshakeError::Failure(err)) => Err(url_error(&format!(
            "[SSL: CERTIFICATE_VERIFY_FAILED] {err}"
        ))),
        Err(native_tls::HandshakeError::WouldBlock(_)) => {
            Err(url_error("_ssl.c:1112: The handshake operation timed out"))
        }
    }
}

/// `urllib.request.urlopen(Request(url, data, headers, method), timeout).read(cap)`: (status, body), or the
/// exception urllib raises (`HTTPError` for a status outside 2xx, carrying its body; `URLError` for a failure while
/// connecting or sending; the raw `http.client` / socket error while reading the response).
pub fn urlopen(
    url: &str,
    method: &str,
    headers: &[(&str, String)],
    data: Option<&[u8]>,
    timeout: f64,
    cap: usize,
) -> Result<(u16, Vec<u8>), PyErr> {
    urlopen_headers(url, method, headers, data, timeout, cap)
        .map(|(status, _, body)| (status, body))
}

/// An answer: its status, its headers as received (name, value) in order, and its body.
pub type Response = (u16, Vec<(String, String)>, Vec<u8>);

/// [`urlopen`] with the response's headers; vulpine-vision reads Frigate's `Set-Cookie` from them, as
/// `HTTPCookieProcessor` does.
pub fn urlopen_headers(
    url: &str,
    method: &str,
    headers: &[(&str, String)],
    data: Option<&[u8]>,
    timeout: f64,
    cap: usize,
) -> Result<Response, PyErr> {
    let target = parse_url(url)?;
    if method.is_empty()
        || crate::guard::has_ws_or_ctrl(method)
        || headers
            .iter()
            .any(|(k, v)| crate::guard::bad_header_name(k) || crate::guard::has_crlf_or_nul(v))
    {
        return Err(PyErr::in_module(
            "http.client",
            "InvalidURL",
            "header or method contains control characters",
        ));
    }
    let raw = match create_connection(&target.host, target.port, timeout) {
        Ok(s) => s,
        Err(e) => {
            let reason = if e.name == "timeout" {
                "timed out".to_string()
            } else {
                e.msg.clone()
            };
            return Err(url_error(&reason));
        }
    };
    let mut stream: Box<dyn Stream> = if target.tls {
        tls_wrap(&tls_connector()?, &target.host, raw)?
    } else {
        Box::new(raw)
    };
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nAccept-Encoding: identity\r\n",
        target.selector
    );
    if let Some(body) = data {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str(&format!("Host: {}\r\n", target.host_header));
    let mut has_ua = false;
    for (name, value) in headers {
        has_ua |= name.eq_ignore_ascii_case("user-agent");
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_ua {
        req.push_str("User-Agent: vulpine-home\r\n");
    }
    req.push_str("Connection: close\r\n\r\n");
    let mut bytes: Vec<u8> = req.chars().map(|c| u32::from(c).min(255) as u8).collect();
    if let Some(body) = data {
        bytes.extend_from_slice(body);
    }
    if let Err(e) = stream.write_all(&bytes) {
        let pe = sock_err(&e);
        return Err(url_error(&pe.msg));
    }
    let mut reader = Reader {
        stream,
        buf: Vec::new(),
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
    let mut received: Vec<(String, String)> = Vec::new();
    while let Some(line) = reader.line()? {
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if received.len() >= crate::guard::MAX_HTTP_HEADERS {
            return Err(PyErr::in_module(
                "http.client",
                "HTTPException",
                "got more than 256 headers",
            ));
        }
        let l = String::from_utf8_lossy(&line);
        if let Some((k, v)) = l.split_once(':') {
            received.push((k.trim().to_string(), v.trim().to_string()));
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
    if method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status) {
        length = Some(0);
    }
    if !(200..300).contains(&status) {
        let body = reader
            .body(length, chunked, crate::guard::MAX_HTTP_ERROR_BYTES)
            .unwrap_or_default();
        let mut e = PyErr::in_module(
            "urllib.error",
            "HTTPError",
            format!("HTTP Error {status}: {reason}"),
        );
        e.http = Some((status, body));
        return Err(e);
    }
    let body = reader.body(length, chunked, cap)?;
    Ok((status, received, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_random_source_that_cannot_be_read_is_an_error_never_zeros() {
        assert_eq!(random_bytes(32).unwrap().len(), 32);
        assert_ne!(random_bytes(32).unwrap(), vec![0u8; 32]);
        let missing = random_bytes_from("/nonexistent/urandom", 32).unwrap_err();
        assert_eq!(missing.name, "FileNotFoundError");
        // A source that ends early is refused too, not padded.
        assert!(random_bytes_from("/dev/null", 32).is_err());
    }

    #[test]
    fn bytes_repr_matches_python() {
        assert_eq!(
            repr_bytes(b"HTTP/1.1 403 Forbidden\r\nX: 'a'"),
            "b\"HTTP/1.1 403 Forbidden\\r\\nX: 'a'\""
        );
    }
}
