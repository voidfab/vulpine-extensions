use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use vulpine_helper_support::best_effort;

pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_HTTP_ERROR_BYTES: usize = 1024 * 1024;
pub const MAX_HTTP_HEADER_LINE: usize = 64 * 1024;
pub const MAX_HTTP_HEADERS: usize = 256;
pub const MAX_HA_BODY_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_WS_HANDSHAKE_BYTES: usize = 64 * 1024;
pub const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MQTT_PACKET_BYTES: usize = 16 * 1024 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn read_regular_bounded(path: &str, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut out = Vec::new();
    file.take(limit as u64).read_to_end(&mut out)?;
    Ok(out)
}

pub fn prepare_dir_0700(dir: &str) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    if !handle.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a regular directory",
        ));
    }
    handle.set_permissions(std::fs::Permissions::from_mode(0o700))
}

pub fn write_atomic_0600(dir: &str, name: &str, data: &[u8]) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid name"));
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let target = format!("{dir}/{name}");
    let temp = format!("{dir}/.{name}.{}.{seq}.tmp", std::process::id());
    best_effort::remove_file(&temp);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temp)
        .and_then(|mut f| {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(data)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, &target));
    if written.is_err() {
        best_effort::remove_file(&temp);
    }
    written
}

pub fn has_crlf_or_nul(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
}

pub fn has_ws_or_ctrl(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7F)
}

pub fn bad_header_name(s: &str) -> bool {
    s.is_empty() || s.bytes().any(|b| b <= 0x20 || b == 0x7F || b == b':')
}

fn redact_url_userinfo(token: &str) -> Option<String> {
    let scheme_end = token.find("://")?;
    let after = &token[scheme_end + 3..];
    let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..authority_end];
    let at = authority.rfind('@')?;
    Some(format!(
        "{}://[REDACTED]@{}",
        &token[..scheme_end],
        &after[at + 1..]
    ))
}

pub fn safe_ha_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub fn safe_mqtt_prefix(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && !s.chars().any(|c| c.is_control() || matches!(c, '+' | '#'))
}

pub fn safe_mqtt_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '+' | '#'))
}

pub fn redact_secret(text: &str, secret: &str) -> String {
    let mut s = if secret.len() >= 4 {
        text.replace(secret, "[REDACTED]")
    } else {
        text.to_string()
    };
    let mut clean = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' || (ch == '\x1b' && chars.peek() == Some(&'\\')) {
                            if ch == '\x1b' {
                                let _ = chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(
            c,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
        ) {
            continue;
        }
        if c.is_control() {
            if matches!(c, '\n' | '\r' | '\t') {
                clean.push(' ');
            }
            continue;
        }
        clean.push(c);
    }
    s = clean;
    let mut out = Vec::new();
    let mut redact_next = false;
    let mut auth_scheme_pending = false;
    for token in s.split(' ') {
        let low = token.to_ascii_lowercase();
        if auth_scheme_pending {
            auth_scheme_pending = false;
            if matches!(low.as_str(), "bearer" | "basic" | "token" | "digest") {
                out.push(token.to_string());
                redact_next = true;
                continue;
            }
            out.push("[REDACTED]".to_string());
            continue;
        }
        if redact_next {
            out.push("[REDACTED]".to_string());
            redact_next = false;
            continue;
        }
        if low == "authorization:" {
            out.push(token.to_string());
            auth_scheme_pending = true;
            continue;
        }
        if matches!(low.as_str(), "bearer" | "x-api-key:") {
            out.push(token.to_string());
            redact_next = true;
            continue;
        }
        if let Some(redacted_url) = redact_url_userinfo(token) {
            out.push(redacted_url);
            continue;
        }
        if let Some((k, v)) = token.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if !v.is_empty()
                && (kl.contains("token")
                    || kl.contains("password")
                    || kl.contains("passwd")
                    || kl.contains("secret")
                    || kl.contains("api_key")
                    || kl.contains("apikey"))
            {
                out.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        if token.starts_with("sk-") && token.len() >= 12 {
            out.push("[REDACTED]".to_string());
            continue;
        }
        out.push(token.to_string());
    }
    out.join(" ")
}
