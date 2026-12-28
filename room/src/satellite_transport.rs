//! POSIX Unix socket (`O_NOFOLLOW` / `AT_SYMLINK_NOFOLLOW` / peer UID) and
//! strict loopback HTTP/1.1 transport for the `satellite` driver.

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{
    sanitize_reply_str, validate_unix_socket_path, MAX_HTTP_HEADERS, MAX_HTTP_HEAD_BYTES,
    MAX_RESPONSE_BYTES,
};
use crate::net::{self, PyErr};
use crate::pyjson::{self, Value};
use crate::{err, os_err_file, timed_out, Fail, R};
use vulpine_helper_support::best_effort;

struct OwnedFd(libc::c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: closing an owned file descriptor returned by open().
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

pub(super) fn verify_and_connect_unix(path: &str, timeout: Duration) -> R<UnixStream> {
    validate_unix_socket_path(path).map_err(|m| Fail::Py(PyErr::new("ValueError", m)))?;
    let p = Path::new(path);
    let parent = p
        .parent()
        .and_then(|d| d.to_str())
        .ok_or_else(|| Fail::Py(PyErr::new("ValueError", "invalid control_socket parent")))?;
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Fail::Py(PyErr::new("ValueError", "invalid control_socket filename")))?;
    let c_parent = CString::new(parent).map_err(|_interior_nul| {
        Fail::Py(PyErr::new("ValueError", "embedded NUL in parent path"))
    })?;
    let c_name = CString::new(name).map_err(|_interior_nul| {
        Fail::Py(PyErr::new("ValueError", "embedded NUL in socket name"))
    })?;
    // SAFETY: valid NUL-terminated path passed to open(2) with O_DIRECTORY|O_CLOEXEC.
    let dir_raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if dir_raw < 0 {
        return Err(os_err_file(&std::io::Error::last_os_error(), parent));
    }
    let dir_fd = OwnedFd(dir_raw);
    // SAFETY: zeroed libc::stat filled by fstat(2) on an open directory fd.
    let mut dir_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir_fd.0 is a valid open descriptor and dir_st is owned.
    if unsafe { libc::fstat(dir_fd.0, &mut dir_st) } != 0 {
        return Err(os_err_file(&std::io::Error::last_os_error(), parent));
    }
    if (dir_st.st_mode & 0o002) != 0 && (dir_st.st_mode & 0o1000) == 0 {
        return err(
            "PermissionError",
            "refusing control socket in world-writable directory",
        );
    }
    // SAFETY: zeroed libc::stat filled by fstatat(2) with AT_SYMLINK_NOFOLLOW.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir_fd.0 is open, c_name is NUL-terminated, st is owned.
    if unsafe {
        libc::fstatat(
            dir_fd.0,
            c_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(os_err_file(&std::io::Error::last_os_error(), path));
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        return err("ValueError", "refusing symlink control socket");
    }
    if kind != libc::S_IFSOCK {
        return err("ValueError", "control socket path is not a unix socket");
    }
    // SAFETY: geteuid(2) has no preconditions.
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        return err("PermissionError", "control socket is owned by another user");
    }
    if (st.st_mode & 0o002) != 0 {
        return err("PermissionError", "refusing world-writable control socket");
    }
    // Defense-in-depth O_NOFOLLOW probe: a regular file/FIFO/dir would open, a symlink returns ELOOP.
    // SAFETY: dir_fd.0 is open and c_name is NUL-terminated.
    let probe_fd = unsafe {
        libc::openat(
            dir_fd.0,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if probe_fd >= 0 {
        // SAFETY: closing descriptor just opened by openat(2).
        unsafe {
            libc::close(probe_fd);
        }
        return err("ValueError", "control socket path is not a unix socket");
    }
    let open_err = std::io::Error::last_os_error();
    match open_err.raw_os_error() {
        Some(libc::ELOOP) => return err("ValueError", "refusing symlink control socket"),
        Some(libc::ENOENT) => return Err(os_err_file(&open_err, path)),
        _ => {}
    }
    let stream = UnixStream::connect(path).map_err(|e| Fail::Py(net::sock_err(&e)))?;
    verify_unix_peer_uid(&stream, my_uid)?;
    best_effort::socket_set(stream.set_read_timeout(Some(timeout)));
    best_effort::socket_set(stream.set_write_timeout(Some(timeout)));
    Ok(stream)
}

#[cfg(target_os = "macos")]
fn verify_unix_peer_uid(stream: &UnixStream, expected_uid: libc::uid_t) -> R<()> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: stream.as_raw_fd() is a connected unix socket fd and pointers are owned.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) } == 0
        && euid != expected_uid
    {
        return err(
            "PermissionError",
            "control socket peer is owned by another user",
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_unix_peer_uid(stream: &UnixStream, expected_uid: libc::uid_t) -> R<()> {
    // SAFETY: zeroed ucred struct filled by getsockopt(SO_PEERCRED).
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: stream.as_raw_fd() is a connected unix socket fd and cred/len are owned.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc == 0 && cred.uid != expected_uid {
        return err(
            "PermissionError",
            "control socket peer is owned by another user",
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn verify_unix_peer_uid(_stream: &UnixStream, _expected_uid: libc::uid_t) -> R<()> {
    Ok(())
}

pub(super) fn read_unix_json_line(stream: &mut UnixStream, timeout: Duration) -> R<Value> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(pos);
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            timed_out(timeout.as_secs_f64());
            return Err(Fail::Py(PyErr::in_module(
                "socket",
                "timeout",
                "satellite control socket timed out",
            )));
        }
        best_effort::socket_set(stream.set_read_timeout(Some(left)));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_RESPONSE_BYTES {
                    return err(
                        "RuntimeError",
                        format!("satellite response exceeds {MAX_RESPONSE_BYTES} bytes"),
                    );
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                timed_out(timeout.as_secs_f64());
                return Err(Fail::Py(PyErr::in_module(
                    "socket",
                    "timeout",
                    "satellite control socket timed out",
                )));
            }
            Err(e) => return Err(Fail::Py(net::sock_err(&e))),
        }
    }
    if buf.is_empty() {
        return err("ConnectionError", "satellite control socket closed empty");
    }
    parse_json_object(&buf, "satellite control response must be a JSON object")
}

pub(super) fn http_loopback_json(
    addr: SocketAddr,
    host_header: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    token: Option<&str>,
    timeout: Duration,
) -> R<(u16, Value)> {
    if method.is_empty()
        || crate::byte_range::has_ws_or_ctrl(method)
        || path.is_empty()
        || crate::byte_range::has_ws_or_ctrl(path)
        || host_header.is_empty()
        || crate::byte_range::has_ws_or_ctrl(host_header)
        || token.is_some_and(crate::byte_range::has_crlf_or_nul)
    {
        return err(
            "ValueError",
            "satellite HTTP request contains control characters",
        );
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            timed_out(timeout.as_secs_f64());
        }
        Fail::Py(net::sock_err(&e))
    })?;
    best_effort::socket_set(stream.set_write_timeout(Some(timeout)));
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(bytes) = body {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| Fail::Py(net::sock_err(&e)))?;
    if let Some(bytes) = body {
        stream
            .write_all(bytes)
            .map_err(|e| Fail::Py(net::sock_err(&e)))?;
    }
    best_effort::said(stream.flush());

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let max_wire = MAX_HTTP_HEAD_BYTES + MAX_RESPONSE_BYTES + 1024;
    let mut head_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut status_code: u16 = 0;

    loop {
        if let Some(end) = head_end {
            if !is_chunked {
                if let Some(cl) = content_length {
                    if raw.len().saturating_sub(end) >= cl {
                        break;
                    }
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            timed_out(timeout.as_secs_f64());
            return Err(Fail::Py(PyErr::in_module(
                "socket",
                "timeout",
                "satellite HTTP request timed out",
            )));
        }
        best_effort::socket_set(stream.set_read_timeout(Some(left)));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > max_wire {
                    return err(
                        "RuntimeError",
                        format!("satellite HTTP response exceeds {MAX_RESPONSE_BYTES} bytes"),
                    );
                }
                raw.extend_from_slice(&chunk[..n]);
                if head_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let end = pos + 4;
                        if end > MAX_HTTP_HEAD_BYTES {
                            return err("RuntimeError", "satellite HTTP headers too large");
                        }
                        let (sc, cl, ch) = parse_http_head(&raw[..pos])?;
                        status_code = sc;
                        content_length = cl;
                        is_chunked = ch;
                        head_end = Some(end);
                    } else if raw.len() > MAX_HTTP_HEAD_BYTES {
                        return err("RuntimeError", "satellite HTTP headers too large");
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                timed_out(timeout.as_secs_f64());
                return Err(Fail::Py(PyErr::in_module(
                    "socket",
                    "timeout",
                    "satellite HTTP request timed out",
                )));
            }
            Err(e) => return Err(Fail::Py(net::sock_err(&e))),
        }
    }
    let Some(end) = head_end else {
        return err("ConnectionError", "satellite HTTP connection closed early");
    };
    if (300..400).contains(&status_code) {
        return err(
            "RuntimeError",
            format!("satellite control endpoint returned redirect HTTP {status_code}; redirects are forbidden"),
        );
    }
    let raw_body = &raw[end..];
    let body_bytes = if is_chunked {
        decode_chunked_bounded(raw_body)?
    } else if let Some(cl) = content_length {
        if raw_body.len() < cl {
            return err("ConnectionError", "satellite HTTP truncated response body");
        }
        raw_body[..cl].to_vec()
    } else {
        if raw_body.len() > MAX_RESPONSE_BYTES {
            return err(
                "RuntimeError",
                format!("satellite HTTP response exceeds {MAX_RESPONSE_BYTES} bytes"),
            );
        }
        raw_body.to_vec()
    };
    if !(200..300).contains(&status_code) {
        let detail = sanitize_reply_str(&String::from_utf8_lossy(&body_bytes));
        if matches!(status_code, 502..=504) {
            return err(
                "ConnectionError",
                format!("satellite unavailable (HTTP {status_code}): {detail}"),
            );
        }
        return Err(Fail::Py(PyErr::in_module(
            "urllib.error",
            "HTTPError",
            format!("HTTP Error {status_code}: {detail}"),
        )));
    }
    if body_bytes.is_empty() {
        return err("RuntimeError", "satellite HTTP response body is empty");
    }
    let val = parse_json_object(&body_bytes, "satellite HTTP response must be a JSON object")?;
    Ok((status_code, val))
}

fn parse_http_head(head_bytes: &[u8]) -> R<(u16, Option<usize>, bool)> {
    let head_str = String::from_utf8_lossy(head_bytes);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    let code_s = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/1.") {
        return err("RuntimeError", "invalid satellite HTTP status line");
    }
    let status_code = code_s.parse::<u16>().map_err(|_not_a_number| {
        Fail::Py(PyErr::new(
            "RuntimeError",
            "invalid satellite HTTP status code",
        ))
    })?;
    let mut content_length = None;
    let mut is_chunked = false;
    let mut hcount = 0usize;
    for line in lines {
        hcount += 1;
        if hcount > MAX_HTTP_HEADERS {
            return err("RuntimeError", "satellite HTTP too many headers");
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                let cl = v.trim().parse::<usize>().map_err(|_not_a_number| {
                    Fail::Py(PyErr::new("RuntimeError", "invalid Content-Length"))
                })?;
                if cl > MAX_RESPONSE_BYTES {
                    return err(
                        "RuntimeError",
                        format!("satellite HTTP response exceeds {MAX_RESPONSE_BYTES} bytes"),
                    );
                }
                if content_length.is_some_and(|prev| prev != cl) {
                    return err("RuntimeError", "conflicting Content-Length");
                }
                content_length = Some(cl);
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    Ok((status_code, content_length, is_chunked))
}

fn decode_chunked_bounded(mut data: &[u8]) -> R<Vec<u8>> {
    const MAX_CHUNKS: usize = 65_536;
    let mut out = Vec::new();
    let mut chunks = 0usize;
    loop {
        chunks += 1;
        if chunks > MAX_CHUNKS {
            return err("RuntimeError", "too many chunks in satellite response");
        }
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            return err("RuntimeError", "malformed chunked response from satellite");
        };
        let size_str = std::str::from_utf8(&data[..pos])
            .ok()
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .unwrap_or("");
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_not_hex| Fail::Py(PyErr::new("RuntimeError", "invalid chunk size")))?;
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if out.len().saturating_add(size) > MAX_RESPONSE_BYTES {
            return err(
                "RuntimeError",
                format!("satellite chunked response exceeds {MAX_RESPONSE_BYTES} bytes"),
            );
        }
        let Some(need) = size.checked_add(2) else {
            return err(
                "ConnectionError",
                "truncated chunked response from satellite",
            );
        };
        if data.len() < need || &data[size..need] != b"\r\n" {
            return err(
                "ConnectionError",
                "truncated chunked response from satellite",
            );
        }
        out.extend_from_slice(&data[..size]);
        data = &data[need..];
    }
    Ok(out)
}

fn parse_json_object(bytes: &[u8], non_obj_msg: &str) -> R<Value> {
    let val = pyjson::loads_bytes(bytes).map_err(|(name, msg)| {
        let module = if name == "JSONDecodeError" {
            "json.decoder"
        } else {
            ""
        };
        Fail::Py(PyErr::in_module(module, name, msg))
    })?;
    if !matches!(val, Value::Dict(_)) {
        return err("RuntimeError", non_obj_msg);
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::super::*;

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn next_usize(&mut self, bound: usize) -> usize {
            (self.next_u64() as usize) % bound.max(1)
        }

        fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
            items[self.next_usize(items.len())]
        }
    }

    #[test]
    fn sanitize_text_strips_ansi_osc_c0_c1_bidi_and_is_idempotent_256_trials() {
        let mut rng = SplitMix64(0x9C6F_1D01);
        let frags = [
            "Hello ",
            "kitchen!",
            "\x1b[31m",
            "\x1b[0m",
            "\x1b[38;5;196m",
            "\x1b]0;evil-title\x07",
            "\x1b]52;c;AAAA\x1b\\",
            "\u{009B}2J",
            "\u{202E}",
            "\u{202C}",
            "\u{2066}",
            "\u{2069}",
            "\u{061C}",
            "\u{200E}",
            "\u{200F}",
            "\x00",
            "\x07",
            "\x7F",
            "\r\n",
            "\t",
            "\u{2028}",
            "Dinner is ready",
        ];
        for _ in 0..256 {
            let mut raw = String::new();
            for _ in 0..=rng.next_usize(10) {
                raw.push_str(rng.pick(&frags));
            }
            let clean = sanitize_text(&raw);
            assert_eq!(clean, sanitize_text(&clean), "not idempotent: {clean:?}");
            assert_eq!(clean, clean.trim());
            for c in clean.chars() {
                assert!(!c.is_control(), "control leaked: {c:?} in {clean:?}");
                assert!(!is_bidi_control(c), "bidi leaked: {c:?} in {clean:?}");
                assert_ne!(c, '\x1b');
            }
        }
        assert_eq!(
            sanitize_text("\x1b[31m\x1b]0;x\x07\u{202E}Tea is ready\x1b[0m\x00"),
            "Tea is ready"
        );
        assert!(validate_announce_text("\x1b[31m\u{202E}\x00\t\n ", 2048).is_err());
    }

    #[test]
    fn parse_loopback_url_rejects_ssrf_and_accepts_loopback_256_trials() {
        let mut rng = SplitMix64(0x9C6F_1D02);
        let bad_urls = [
            "",
            "https://127.0.0.1:8080",
            "file:///etc/passwd",
            "http://169.254.169.254:80/latest/meta-data",
            "http://192.0.2.1:8080",
            "http://203.0.113.5:8080",
            "http://0.0.0.0:8080",
            "http://[::]:8080",
            "http://[::ffff:127.0.0.1]:8080",
            "http://[::ffff:169.254.169.254]:80",
            "http://127.0.0.1@169.254.169.254:80",
            "http://localhost.evil.com:8080",
            "http://2130706433:8080",
            "http://127.1:8080",
            "http://0177.0.0.1:8080",
            "http://127.0.0.1:0",
            "http://127.0.0.1",
            "http://127.0.0.1:8080/../secret",
            "http://127.0.0.1:8080/%2e%2e/secret",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#frag",
            "http://127.0.0.1:8080/\r\nX-Injected: 1",
        ];
        for _ in 0..256 {
            let u = rng.pick(&bad_urls);
            assert!(parse_loopback_url(u).is_err(), "SSRF URL accepted: {u:?}");
        }
        let ok1 = parse_loopback_url("http://127.0.0.1:18765").unwrap();
        assert_eq!(ok1.display(), "http://127.0.0.1:18765");
        let ok2 = parse_loopback_url("http://[::1]:18765/api/v1/").unwrap();
        assert_eq!(ok2.display(), "http://[::1]:18765/api/v1");
        let ok3 = parse_loopback_url("http://localhost:9001").unwrap();
        assert_eq!(ok3.display(), "http://127.0.0.1:9001");
    }

    #[test]
    fn validate_unix_socket_path_rejects_traversal_relative_and_oversized() {
        for bad in [
            "",
            "relative.sock",
            "./puck.sock",
            "/var/run/../etc/passwd",
            "/var/run/dir/",
            "/var/run/a\x00b.sock",
            "/var/run/a\nb.sock",
            "/var/run/\u{202E}puck.sock",
            &format!("/var/run/{}.sock", "a".repeat(120)),
        ] {
            assert!(
                validate_unix_socket_path(bad).is_err(),
                "bad socket path accepted: {bad:?}"
            );
        }
        assert!(validate_unix_socket_path("/var/run/vulpine-kitchen.sock").is_ok());
    }

    #[test]
    fn validate_wav_enforces_header_and_size_bounds() {
        assert!(validate_wav(&[], MAX_SATELLITE_WAV_BYTES).is_err());
        assert!(validate_wav(&[0u8; 44], MAX_SATELLITE_WAV_BYTES).is_err());
        let mut hdr = crate::render::wav_header(0, 24_000);
        assert!(validate_wav(&hdr, MAX_SATELLITE_WAV_BYTES).is_err());
        hdr.extend_from_slice(&[1u8; 100]);
        assert!(validate_wav(&hdr, MAX_SATELLITE_WAV_BYTES).is_ok());
        assert!(validate_wav(&hdr, 64).is_err());
    }

    #[test]
    fn http_loopback_guards_crlf_conflicting_cl_and_chunked() {
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(super::http_loopback_json(
            addr,
            "127.0.0.1:1",
            "GET",
            "/ok",
            None,
            Some("tok\r\nX-Evil: 1"),
            Duration::from_secs(1),
        )
        .is_err());
        assert!(super::http_loopback_json(
            addr,
            "127.0.0.1:1\r\nX-Evil: 1",
            "GET",
            "/ok",
            None,
            None,
            Duration::from_secs(1),
        )
        .is_err());
        assert!(super::parse_http_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2"
        )
        .is_err());
        assert!(super::decode_chunked_bounded(b"ffffffffffffffff\r\nabc\r\n").is_err());
    }
}
