//! The `Range: bytes=a-b` of a clip fetch, read as Python's `int()` reads it (the speaker's own requests):
//! `(start, end, status)`, the whole
//! body with 200 when the header is not a usable range.

use std::io::Read;
use std::net::TcpStream;
use std::time::Duration;
use vulpine_helper_support::best_effort;

pub const MAX_HEADER_LINE: usize = 64 * 1024;
pub const MAX_HEADERS: usize = 256;
pub const MAX_ERROR_BODY: usize = 1024 * 1024;
pub const MAX_HTTP_BODY: usize = 64 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ENV_BYTES: usize = 1024 * 1024;
pub const MAX_WAV_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CHILD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_WS_HANDSHAKE: usize = 64 * 1024;
pub const MAX_WS_MESSAGE: usize = 16 * 1024 * 1024;
pub const MAX_SERVER_CONNS: usize = 32;
pub const MAX_STORE_REQUESTS: usize = 4_096;
pub const MAX_SSDP_PACKETS: usize = 2_048;
pub const MAX_SONOS_EVENTS: usize = 4_096;
pub const MAX_REQ_BYTES: usize = 16 * 1024;
pub const MAX_REQ_LINES: usize = 128;

pub fn has_crlf_or_nul(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

pub fn has_ws_or_ctrl(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7F)
}

pub fn bad_header_name(s: &str) -> bool {
    s.is_empty() || s.bytes().any(|b| b <= 0x20 || b == 0x7F || b == b':')
}

pub fn safe_duration(seconds: f64) -> Option<Duration> {
    if seconds.is_finite() && seconds > 0.0 {
        Duration::try_from_secs_f64(seconds).ok()
    } else {
        None
    }
}

pub fn safe_ha_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub fn checked_ha_entity(entity: &str) -> crate::R<String> {
    if !safe_ha_segment(entity) {
        return crate::err("ValueError", "invalid Home Assistant entity id");
    }
    Ok(entity.to_string())
}

pub fn redact_py_err(mut e: crate::net::PyErr, secret: &str) -> crate::net::PyErr {
    if secret.len() >= 4 {
        e.msg = e.msg.replace(secret, "[REDACTED]");
        if let Some((code, body)) = e.http.take() {
            let text = String::from_utf8_lossy(&body).replace(secret, "[REDACTED]");
            e.http = Some((code, text.into_bytes()));
        }
    }
    e
}

pub fn read_regular_bounded(
    path: &str,
    limit: usize,
    follow_symlinks: bool,
) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    if !follow_symlinks {
        flags |= libc::O_NOFOLLOW;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut out = Vec::new();
    file.take(limit as u64).read_to_end(&mut out)?;
    Ok(out)
}

pub fn drain_pipe(pipe: Option<impl Read>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(s) = pipe {
        best_effort::note(
            "read the stream",
            s.take(MAX_CHILD_BYTES as u64).read_to_end(&mut buf),
        );
    }
    buf
}

pub fn open_append_0600(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

pub fn write_atomic_0600(path: &str, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let target = std::path::Path::new(path);
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != ".." && !n.contains('\0'))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid file name")
        })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    best_effort::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(data)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, target));
    if written.is_err() {
        best_effort::remove_file(&tmp);
    }
    written
}

pub fn read_http_lines(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Vec<String>> {
    best_effort::socket_set(stream.set_read_timeout(Some(Duration::from_secs(10))));
    let mut lines: Vec<String> = Vec::new();
    let mut total_bytes: usize = 0;
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            total_bytes = total_bytes.saturating_add(pos + 1);
            if total_bytes > MAX_REQ_BYTES || lines.len() >= MAX_REQ_LINES {
                return None;
            }
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let text: String = line.iter().map(|&b| b as char).collect();
            let text = text.trim_end_matches(['\r', '\n']).to_string();
            if text.is_empty() {
                if lines.is_empty() {
                    continue;
                }
                return Some(lines);
            }
            lines.push(text);
            continue;
        }
        if total_bytes.saturating_add(buf.len()) > MAX_REQ_BYTES {
            return None;
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

pub fn parse_range(rng: &str, len: usize) -> (usize, i64, u16) {
    let full = (0usize, len as i64 - 1, 200u16);
    let Some(spec) = rng.strip_prefix("bytes=") else {
        return full;
    };
    let (a, b) = match spec.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (spec, None),
    };
    if a.is_empty() && b.unwrap_or("").is_empty() {
        return full;
    }
    let int = |s: &str| -> Option<i128> {
        crate::pyjson::py_int(&crate::pyjson::str_of(s)).and_then(|d| d.parse::<i128>().ok())
    };
    let mut start: i128 = 0;
    let mut end: i128 = len as i128 - 1;
    if !a.is_empty() {
        match int(a) {
            Some(v) => start = v,
            None => return full,
        }
    }
    if let Some(b) = b.filter(|b| !b.is_empty()) {
        match int(b) {
            Some(v) => end = v.min(len as i128 - 1),
            None => return full,
        }
    }
    if start >= 0 && start <= end {
        (
            usize::try_from(start).unwrap_or(0),
            i64::try_from(end).unwrap_or(i64::MAX),
            206,
        )
    } else {
        full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_header_and_url_validation_rejects_crlf_and_nul() {
        for bad in ["a\r\nb", "a\nb", "a\rb", "a\0b"] {
            assert!(has_crlf_or_nul(bad));
            assert!(has_ws_or_ctrl(bad));
            assert!(bad_header_name(bad));
            let err = crate::net::urlopen_stream(
                &format!("http://127.0.0.1:1/{bad}"),
                "GET",
                &[],
                None,
                0.1,
            )
            .err()
            .expect("bad url refused");
            assert_eq!(err.name, "InvalidURL");
            let hdr_err = crate::net::urlopen_stream(
                "http://127.0.0.1:1/",
                "GET",
                &[("X-Test", bad.to_string())],
                None,
                0.1,
            )
            .err()
            .expect("bad header value refused");
            assert_eq!(hdr_err.name, "InvalidURL");
            let name_err = crate::net::urlopen_stream(
                "http://127.0.0.1:1/",
                "GET",
                &[(bad, "ok".to_string())],
                None,
                0.1,
            )
            .err()
            .expect("bad header name refused");
            assert_eq!(name_err.name, "InvalidURL");
        }
        assert!(bad_header_name(""));
        assert!(bad_header_name("X:Injected"));
        assert!(!bad_header_name("X-Valid-Header"));
        assert!(!has_crlf_or_nul("safe value 123"));

        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let bads = ['\r', '\n', '\0'];
        for i in 0..128 {
            let mut s = String::new();
            let len = (next_u64() % 16) as usize + 1;
            for _ in 0..len {
                s.push((b'a' + (next_u64() % 26) as u8) as char);
            }
            let pos = (next_u64() as usize) % (s.len() + 1);
            s.insert(pos, bads[i % bads.len()]);
            assert!(has_crlf_or_nul(&s));
            assert!(bad_header_name(&s));
        }
    }
}
