//! Paths (`expanduser`, pathlib's spelling) and the env files: the secret's resolution and `new-secret`.

use super::*;

/// `os.path.expanduser(path)`.
pub fn expanduser(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_string();
    };
    let i = rest.find('/').unwrap_or(rest.len());
    let userhome = if i == 0 {
        match env("HOME") {
            Some(h) => h,
            None => pw_dir(None).unwrap_or_default(),
        }
    } else {
        match pw_dir(Some(&rest[..i])) {
            Some(h) => h,
            None => return path.to_string(),
        }
    };
    let joined = format!("{}{}", userhome.trim_end_matches('/'), &rest[i..]);
    if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    }
}

pub(crate) fn pw_dir(name: Option<&str>) -> Option<String> {
    // SAFETY: getpwnam/getpwuid return a static record or null; the C string is ours for the call.
    unsafe {
        let pw = match name {
            Some(n) => {
                let c = std::ffi::CString::new(n).ok()?;
                libc::getpwnam(c.as_ptr())
            }
            None => libc::getpwuid(libc::getuid()),
        };
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// `str(pathlib.PurePosixPath(path))`: empty and `.` parts dropped, `//` kept as a root of its own.
pub fn pure_path(path: &str) -> String {
    let root = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let joined = format!("{root}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

pub(crate) fn os_stat(path: &str) -> Result<std::fs::Metadata, std::io::Error> {
    std::fs::metadata(if path.is_empty() { "." } else { path })
}

/// `Path.exists()` (3.9): ENOENT, ENOTDIR, EBADF and ELOOP are False; any other error is raised.
pub fn exists(path: &str) -> Result<bool, PyErr> {
    match os_stat(path) {
        Ok(_) => Ok(true),
        Err(e) => match e.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::EBADF | libc::ELOOP) => Ok(false),
            _ => Err(net::file_err(&e, path)),
        },
    }
}

/// `owner_only(path)`: a regular file by `lstat`, owned by this user, with no group or other bits. Anything that
/// cannot be read is not owner-only.
pub fn owner_only(path: &str) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::symlink_metadata(if path.is_empty() { "." } else { path }) else {
        return false;
    };
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    meta.file_type().is_file() && meta.uid() == uid && meta.permissions().mode() & 0o077 == 0
}

fn strerror_of(e: &std::io::Error) -> String {
    e.raw_os_error()
        .map_or_else(|| "OSError".to_string(), net::strerror)
}

/// `_read_regular_bounded(path, MAX_ENV_BYTES, require_owner_only=...)`: the file's text. It opens `O_NOFOLLOW |
/// O_NONBLOCK | O_CLOEXEC`, must be a regular file (owned by this user and closed to group and other when `owner_only`
/// is asked), at most 64 KiB, and UTF-8; every refusal is a ValueError that names the path, never the content.
pub(crate) fn read_regular_bounded(path: &str, owner_only: bool) -> Result<Vec<u32>, PyErr> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path);
    let file = match file {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(value_error(format!("no env file at {path}")));
        }
        Err(e) => {
            return Err(value_error(format!(
                "{path} is not a plain file ({})",
                strerror_of(&e)
            )));
        }
    };
    let meta = file.metadata().map_err(|e| net::file_err(&e, path))?;
    if !meta.file_type().is_file() {
        return Err(value_error(format!("{path} is not a regular file")));
    }
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    if owner_only && (meta.permissions().mode() & 0o077 != 0 || meta.uid() != uid) {
        return Err(value_error(format!(
            "{path} is readable by others (chmod 600 it)"
        )));
    }
    let too_big = || value_error(format!("{path} exceeds {MAX_ENV_BYTES} bytes"));
    if meta.len() > MAX_ENV_BYTES as u64 {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENV_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| net::file_err(&e, path))?;
    if bytes.len() > MAX_ENV_BYTES {
        return Err(too_big());
    }
    pyjson::decode_utf8(&bytes)
        .map_err(|_not_utf8| value_error(format!("{path} is not valid UTF-8")))
}

/// `str.splitlines()`.
pub(crate) fn splitlines(s: &[u32]) -> Vec<&[u32]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let brk = matches!(
            c,
            0x0A | 0x0B | 0x0C | 0x0D | 0x1C | 0x1D | 0x1E | 0x85 | 0x2028 | 0x2029
        );
        if brk {
            out.push(&s[start..i]);
            if c == 0x0D && s.get(i + 1) == Some(&0x0A) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `str.strip(chars)`.
pub(crate) fn strip_chars(s: &[u32], ch: u32) -> &[u32] {
    let start = s.iter().position(|&c| c != ch).unwrap_or(s.len());
    let end = s.iter().rposition(|&c| c != ch).map_or(start, |e| e + 1);
    &s[start..end]
}

/// An env file as `read_env` reads it: insertion order, the last value of a repeated key.
pub type EnvValues = Vec<(Vec<u32>, Vec<u32>)>;

pub(crate) fn env_get<'a>(values: &'a EnvValues, key: &str) -> Option<&'a Vec<u32>> {
    let key = str_of(key);
    values.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

pub(crate) fn env_set(values: &mut EnvValues, key: Vec<u32>, value: Vec<u32>) {
    match values.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => values.push((key, value)),
    }
}

fn parse_env_text(text: &[u32]) -> EnvValues {
    let export = str_of("export ");
    let mut values = EnvValues::new();
    for raw in splitlines(text) {
        let mut line = py_strip_cp(raw);
        if line.starts_with(&export) {
            line = py_strip_cp(&line[export.len()..]);
        }
        if line.is_empty() || line[0] == u32::from('#') {
            continue;
        }
        let Some(eq) = line.iter().position(|&c| c == u32::from('=')) else {
            continue;
        };
        let key = py_strip_cp(&line[..eq]).to_vec();
        let value = strip_chars(
            strip_chars(py_strip_cp(&line[eq + 1..]), u32::from('"')),
            u32::from('\''),
        )
        .to_vec();
        env_set(&mut values, key, value);
    }
    values
}

pub fn read_env(path: &str) -> Result<EnvValues, PyErr> {
    let text = read_regular_bounded(path, false)?;
    Ok(parse_env_text(&text))
}

/// Read an optional env file without an `exists()`/`open()` TOCTOU race: missing paths yield empty values;
/// symlinks, non-regular files, and oversized files fail closed.
pub fn read_env_optional(path: &str) -> Result<EnvValues, PyErr> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::EBADF)
            ) =>
        {
            return Ok(EnvValues::new());
        }
        Err(e) => {
            return Err(value_error(format!(
                "{path} is not a plain file ({})",
                strerror_of(&e)
            )));
        }
    };
    let meta = file.metadata().map_err(|e| net::file_err(&e, path))?;
    if !meta.file_type().is_file() {
        return Err(value_error(format!("{path} is not a regular file")));
    }
    let too_big = || value_error(format!("{path} exceeds {MAX_ENV_BYTES} bytes"));
    if meta.len() > MAX_ENV_BYTES as u64 {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENV_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| net::file_err(&e, path))?;
    if bytes.len() > MAX_ENV_BYTES {
        return Err(too_big());
    }
    let text = pyjson::decode_utf8(&bytes)
        .map_err(|_not_utf8| value_error(format!("{path} is not valid UTF-8")))?;
    Ok(parse_env_text(&text))
}

/// Single-open inspection for `env-file`: returns `(owner_only, secret_set)` from the same verified fd.
pub fn inspect_owner_only_env(path: &str) -> Result<(bool, bool), PyErr> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::EBADF | libc::ELOOP | libc::EISDIR)
            ) =>
        {
            return Ok((false, false));
        }
        Err(e) => {
            if !exists(path)? || !owner_only(path) {
                return Ok((false, false));
            }
            return Err(value_error(format!(
                "{path} is not a plain file ({})",
                strerror_of(&e)
            )));
        }
    };
    let meta = file.metadata().map_err(|e| net::file_err(&e, path))?;
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !meta.file_type().is_file() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
        return Ok((false, false));
    }
    let too_big = || value_error(format!("{path} exceeds {MAX_ENV_BYTES} bytes"));
    if meta.len() > MAX_ENV_BYTES as u64 {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENV_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| net::file_err(&e, path))?;
    if bytes.len() > MAX_ENV_BYTES {
        return Err(too_big());
    }
    let text = pyjson::decode_utf8(&bytes)
        .map_err(|_not_utf8| value_error(format!("{path} is not valid UTF-8")))?;
    let secret_set = env_get(&parse_env_text(&text), SECRET_VAR).is_some_and(|s| !s.is_empty());
    Ok((true, secret_set))
}

/// `--env-file` when given; else a file Vulpine's own install writes, when there is one.
pub fn resolve_env_file(given: Option<&str>) -> Result<String, PyErr> {
    if let Some(g) = given.filter(|g| !g.is_empty()) {
        return Ok(pure_path(&expanduser(g)));
    }
    let candidates = [
        pure_path(&expanduser(GATEWAY_ENV_FILE)),
        pure_path(&expanduser(MIRROR_ENV_FILE)),
    ];
    for candidate in &candidates {
        if exists(candidate)? {
            return Ok(candidate.clone());
        }
    }
    Err(value_error(
        "no env file: pass --env-file FILE (`vulpine-frigate-relay new-secret --env-file FILE` makes one)",
    ))
}

pub fn env_source(path: &str) -> &'static str {
    for (name, label) in [
        (GATEWAY_ENV_FILE, "gateway.env"),
        (MIRROR_ENV_FILE, "overlay.env.mirror"),
    ] {
        if path == pure_path(&expanduser(name)) {
            return label;
        }
    }
    "--env-file"
}

/// The secret from an owner-only env file; the error names what is wrong, never the value.
pub fn load_secret(path: &str) -> Result<Vec<u32>, PyErr> {
    let text = read_regular_bounded(path, true)?;
    let values = parse_env_text(&text);
    let secret = match env_get(&values, SECRET_VAR) {
        Some(s) if !s.is_empty() => s.clone(),
        _ => return Err(value_error(format!("{SECRET_VAR} is not set in {path}"))),
    };
    key_bytes(&secret)?;
    Ok(secret)
}

/// Append `VULPINE_WEBHOOK_FRIGATE_SECRET=whsec_<32 random bytes>` to `path` (created 0600; an existing file must
/// be a regular file of this user's, closed to group and other, at most 64 KiB, valid UTF-8, and not hold the
/// variable). Prints no secret.
pub fn new_secret(path: &str) -> Result<Value, PyErr> {
    new_secret_with(path, net::random_bytes)
}

/// [`new_secret`] over a random source; without randomness no secret is written and no file is made.
pub(crate) fn new_secret_with(
    path: &str,
    random: fn(usize) -> Result<Vec<u8>, PyErr>,
) -> Result<Value, PyErr> {
    use std::io::{Read, Seek};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let secret = format!("{SECRET_PREFIX}{}", net::b64(&random(32)?));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            value_error(format!(
                "{path} cannot be opened safely ({})",
                strerror_of(&e)
            ))
        })?;
    let meta = file.metadata().map_err(|e| net::file_err(&e, path))?;
    if !meta.file_type().is_file() {
        return Err(value_error(format!("{path} is not a regular file")));
    }
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    if meta.permissions().mode() & 0o077 != 0 || meta.uid() != uid {
        return Err(value_error(format!(
            "{path} is readable by others (chmod 600 it first)"
        )));
    }
    let too_big = || value_error(format!("{path} exceeds {MAX_ENV_BYTES} bytes"));
    if meta.len() > MAX_ENV_BYTES as u64 {
        return Err(too_big());
    }
    let mut existing = Vec::new();
    (&mut file)
        .take(MAX_ENV_BYTES as u64 + 1)
        .read_to_end(&mut existing)
        .map_err(|e| net::file_err(&e, path))?;
    if existing.len() > MAX_ENV_BYTES {
        return Err(too_big());
    }
    if !existing.is_empty() {
        let text = pyjson::decode_utf8(&existing)
            .map_err(|_not_utf8| value_error(format!("{path} is not valid UTF-8")))?;
        if env_get(&parse_env_text(&text), SECRET_VAR).is_some() {
            return Err(value_error(format!(
                "{SECRET_VAR} is already set in {path}; remove its line to rotate"
            )));
        }
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| net::file_err(&e, path))?;
    let mut line = Vec::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        line.push(b'\n');
    }
    line.extend_from_slice(format!("{SECRET_VAR}={secret}\n").as_bytes());
    if existing.len().saturating_add(line.len()) > MAX_ENV_BYTES {
        return Err(too_big());
    }
    file.seek(std::io::SeekFrom::End(0))
        .map_err(|e| net::os_err(&e))?;
    file.write_all(&line).map_err(|e| net::os_err(&e))?;
    Ok(Value::Dict(vec![
        (str_of("ok"), Value::Bool(true)),
        (str_of("file"), Value::str(path)),
        (str_of("var"), Value::str(SECRET_VAR)),
    ]))
}
