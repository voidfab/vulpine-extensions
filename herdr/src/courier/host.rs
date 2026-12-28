//! The courier's edges, each the way courier.py meets it under `/usr/bin/python3` 3.9.6: `subprocess.run(argv,
//! capture_output=True, text=True, timeout=10)` (strict UTF-8, universal newlines, the timeout), a text-mode read
//! (whole for the ledger, in 8,192-byte chunks for the room file, so a decode error names the chunk's position),
//! `os.makedirs`, `os.open` + `flock`, `tempfile.mkstemp` + `os.replace`, `os.access`, `os.uname`, the clock, and
//! the `OSError` / `UnicodeDecodeError` text a traceback ends with.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::courier::pyval;

/// Python's exception class for an errno (the subclasses `OSError` maps to).
fn os_error_class(code: i32) -> &'static str {
    match code {
        libc::ENOENT => "FileNotFoundError",
        libc::EACCES | libc::EPERM => "PermissionError",
        libc::EEXIST => "FileExistsError",
        libc::ENOTDIR => "NotADirectoryError",
        libc::EISDIR => "IsADirectoryError",
        libc::EINTR => "InterruptedError",
        libc::EAGAIN => "BlockingIOError",
        _ => "OSError",
    }
}

fn path_repr(p: &OsStr) -> String {
    pyval::repr_cps(&surrogateescape(p.as_bytes()))
}

/// The traceback's last line for an `OSError` with one or two file names.
pub fn os_error_line(error: &std::io::Error, path: &OsStr, dst: Option<&OsStr>) -> String {
    let Some(code) = error.raw_os_error() else {
        return format!("OSError: {error}");
    };
    let text = error.to_string();
    let strerror = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text)
        .to_string();
    let mut line = format!(
        "{}: [Errno {code}] {strerror}: {}",
        os_error_class(code),
        path_repr(path)
    );
    if let Some(dst) = dst {
        line.push_str(&format!(" -> {}", path_repr(dst)));
    }
    line
}

/// `bytes.decode` of argv / environ under `PYTHONUTF8=1`: UTF-8 with `surrogateescape`.
pub fn surrogateescape(b: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match utf8_step(b, i, true) {
            Step::Char(c, len) => {
                out.push(c);
                i += len;
            }
            Step::Bad { len, .. } | Step::Short { len, .. } => {
                for &byte in &b[i..i + len.max(1)] {
                    out.push(0xDC00 + u32::from(byte));
                }
                i += len.max(1);
            }
        }
    }
    out
}

/// The inverse of [`surrogateescape`]: code points back to the bytes an argv or a path carries.
pub fn to_os(s: &[u32]) -> OsString {
    let mut out = Vec::with_capacity(s.len());
    for &c in s {
        if (0xDC80..=0xDCFF).contains(&c) {
            out.push((c - 0xDC00) as u8);
        } else if let Some(ch) = char::from_u32(c) {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
    }
    OsString::from_vec(out)
}

enum Step {
    Char(u32, usize),
    /// An invalid start or continuation: the strict decoder's error range is `len` bytes.
    Bad {
        len: usize,
        why: &'static str,
    },
    /// A valid prefix cut off by the end of the input.
    Short {
        len: usize,
        surrogate: bool,
    },
}

/// One step of CPython 3.9's UTF-8 decoder (`unicode_decode_utf8` and its `asciilib_utf8_decode`).
fn utf8_step(b: &[u8], i: usize, _final: bool) -> Step {
    let c0 = b[i];
    let cont = |k: usize| b.get(i + k).copied();
    let is_cont = |c: u8| (0x80..=0xBF).contains(&c);
    match c0 {
        0x00..=0x7F => Step::Char(u32::from(c0), 1),
        0xC2..=0xDF => match cont(1) {
            None => Step::Short {
                len: 1,
                surrogate: false,
            },
            Some(c1) if is_cont(c1) => {
                Step::Char((u32::from(c0 & 0x1F) << 6) | u32::from(c1 & 0x3F), 2)
            }
            Some(_) => Step::Bad {
                len: 1,
                why: "invalid continuation byte",
            },
        },
        0xE0..=0xEF => {
            let Some(c1) = cont(1) else {
                return Step::Short {
                    len: 1,
                    surrogate: false,
                };
            };
            let bad1 = !is_cont(c1) || if c1 < 0xA0 { c0 == 0xE0 } else { c0 == 0xED };
            if bad1 {
                // a truncated surrogate (\xED\xA0-\xBF) at the end of a non-final chunk waits for more
                if c0 == 0xED && (0xA0..=0xBF).contains(&c1) && cont(2).is_none() {
                    return Step::Short {
                        len: 2,
                        surrogate: true,
                    };
                }
                return Step::Bad {
                    len: 1,
                    why: "invalid continuation byte",
                };
            }
            let Some(c2) = cont(2) else {
                return Step::Short {
                    len: 2,
                    surrogate: false,
                };
            };
            if !is_cont(c2) {
                return Step::Bad {
                    len: 2,
                    why: "invalid continuation byte",
                };
            }
            Step::Char(
                (u32::from(c0 & 0x0F) << 12) | (u32::from(c1 & 0x3F) << 6) | u32::from(c2 & 0x3F),
                3,
            )
        }
        0xF0..=0xF4 => {
            let Some(c1) = cont(1) else {
                return Step::Short {
                    len: 1,
                    surrogate: false,
                };
            };
            let bad1 = !is_cont(c1) || if c1 < 0x90 { c0 == 0xF0 } else { c0 == 0xF4 };
            if bad1 {
                return Step::Bad {
                    len: 1,
                    why: "invalid continuation byte",
                };
            }
            let Some(c2) = cont(2) else {
                return Step::Short {
                    len: 2,
                    surrogate: false,
                };
            };
            if !is_cont(c2) {
                return Step::Bad {
                    len: 2,
                    why: "invalid continuation byte",
                };
            }
            let Some(c3) = cont(3) else {
                return Step::Short {
                    len: 3,
                    surrogate: false,
                };
            };
            if !is_cont(c3) {
                return Step::Bad {
                    len: 3,
                    why: "invalid continuation byte",
                };
            }
            Step::Char(
                (u32::from(c0 & 0x07) << 18)
                    | (u32::from(c1 & 0x3F) << 12)
                    | (u32::from(c2 & 0x3F) << 6)
                    | u32::from(c3 & 0x3F),
                4,
            )
        }
        _ => Step::Bad {
            len: 1,
            why: "invalid start byte",
        },
    }
}

fn decode_error(b: &[u8], start: usize, end: usize, why: &str) -> String {
    if end - start == 1 {
        format!(
            "UnicodeDecodeError: 'utf-8' codec can't decode byte 0x{:02x} in position {start}: {why}",
            b[start]
        )
    } else {
        format!(
            "UnicodeDecodeError: 'utf-8' codec can't decode bytes in position {start}-{}: {why}",
            end - 1
        )
    }
}

/// One incremental decode: the code points and the bytes left over (a cut-off sequence when not `final`), or the
/// traceback's last line.
pub fn decode_part(b: &[u8], fin: bool) -> Result<(Vec<u32>, usize), String> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match utf8_step(b, i, fin) {
            Step::Char(c, len) => {
                out.push(c);
                i += len;
            }
            Step::Bad { len, why } => return Err(decode_error(b, i, i + len, why)),
            Step::Short { .. } if !fin => return Ok((out, i)),
            Step::Short {
                surrogate: true, ..
            } => return Err(decode_error(b, i, i + 1, "invalid continuation byte")),
            Step::Short { .. } => {
                return Err(decode_error(b, i, b.len(), "unexpected end of data"))
            }
        }
    }
    Ok((out, b.len()))
}

/// `bytes.decode("utf-8")` (strict, final).
pub fn decode_strict(b: &[u8]) -> Result<Vec<u32>, String> {
    decode_part(b, true).map(|(text, _)| text)
}

/// A text-mode reader's decode of a whole file read in `chunk`-byte reads (TextIOWrapper's `_CHUNK_SIZE`).
pub fn decode_chunked(b: &[u8], chunk: usize) -> Result<Vec<u32>, String> {
    let chunk = chunk.max(1);
    let mut out = Vec::with_capacity(b.len());
    let mut pending: Vec<u8> = Vec::new();
    let mut at = 0;
    loop {
        let piece = &b[at..(at + chunk).min(b.len())];
        let fin = piece.is_empty();
        at += piece.len();
        let mut input = std::mem::take(&mut pending);
        input.extend_from_slice(piece);
        let (text, used) = decode_part(&input, fin)?;
        out.extend(text);
        pending = input[used..].to_vec();
        if fin {
            return Ok(out);
        }
    }
}

/// `text.replace("\r\n", "\n").replace("\r", "\n")`.
pub fn universal_newlines(s: &[u32]) -> Vec<u32> {
    crate::pyjson::universal_newlines(s)
}

/// How a `subprocess.run` ended for the courier: the exit status and both streams, or a failure Python raises.
pub enum Ran {
    Done {
        ok: bool,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// `OSError` at spawn (no such program, not executable, a folder) or `TimeoutExpired`.
    Failed,
}

pub const MAX_CHILD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

pub fn read_regular_bounded(
    path: &Path,
    limit: usize,
    follow_symlinks: bool,
) -> std::io::Result<Vec<u8>> {
    let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    if !follow_symlinks {
        flags |= libc::O_NOFOLLOW;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !meta.is_file() {
        if path == Path::new("/dev/null")
            && std::fs::metadata("/dev/null").is_ok_and(|null_meta| {
                meta.dev() == null_meta.dev() && meta.ino() == null_meta.ino()
            })
        {
            return Ok(Vec::new());
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Sends one pipe's bytes at its end. Never joined: a process outside the child's group can hold the write end open
/// past the kill, and `subprocess.run` does not wait for it either.
fn reader(pipe: impl Read + Send + 'static, tx: mpsc::Sender<(u8, Vec<u8>)>, which: u8) {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.take(MAX_CHILD_BYTES as u64).read_to_end(&mut buf);
        #[expect(clippy::let_underscore_must_use, reason = "the receiver may be gone")]
        let _ = tx.send((which, buf));
    });
}

fn kill_group_and_reap(child: &mut Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: child was spawned with process_group(0), so -pgid targets only its process group.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    #[expect(clippy::let_underscore_must_use, reason = "it may have exited already")]
    let _ = child.kill();
    #[expect(clippy::let_underscore_must_use, reason = "reaps it; status not read")]
    let _ = child.wait();
}

/// A git spawn: the program's file name is `git`.
fn is_git(program: &OsStr) -> bool {
    Path::new(program).file_name() == Some(OsStr::new("git"))
}

/// True when a global git config file git would read exists but this process may not read it, as under
/// a sandbox profile (git dies with "unable to access ... Operation not permitted" on such a file). The files are git's own: `GIT_CONFIG_GLOBAL` alone when set, else `<home>/.gitconfig` and
/// `$XDG_CONFIG_HOME/git/config` (default `<home>/.config/git/config`), each followed through the `path =` lines
/// of its `[include]` / `[includeIf]` sections. A missing file is fine, and readable ones stay in
/// force, so an unconfined run keeps its identity and credential helper.
pub fn global_gitconfig_unreadable(home: &Path) -> bool {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    global_gitconfig_unreadable_in(
        home,
        env_path("XDG_CONFIG_HOME").as_deref(),
        env_path("GIT_CONFIG_GLOBAL").as_deref(),
    )
}

/// [`global_gitconfig_unreadable`] with the two environment inputs passed in.
pub fn global_gitconfig_unreadable_in(
    home: &Path,
    xdg_config_home: Option<&Path>,
    git_config_global: Option<&Path>,
) -> bool {
    let roots: Vec<PathBuf> = match git_config_global {
        Some(file) => vec![file.to_path_buf()],
        None => vec![
            home.join(".gitconfig"),
            xdg_config_home
                .map_or_else(|| home.join(".config"), Path::to_path_buf)
                .join("git/config"),
        ],
    };
    roots
        .iter()
        .any(|file| config_chain_unreadable(file, home, 0))
}

/// git stops following includes at ten levels.
const MAX_INCLUDE_DEPTH: usize = 10;
/// `_MAX_CONFIG_BYTES`.
const MAX_CONFIG_BYTES: u64 = 256 * 1024;

fn config_chain_unreadable(file: &Path, home: &Path, depth: usize) -> bool {
    use std::io::ErrorKind;
    // Without O_NONBLOCK the open of a FIFO waits for a writer, outside every timeout.
    let handle = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(file)
    {
        Ok(handle) => handle,
        Err(e) => return e.kind() == ErrorKind::PermissionDenied,
    };
    if depth >= MAX_INCLUDE_DEPTH || !handle.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut raw = Vec::new();
    if let Err(e) = handle.take(MAX_CONFIG_BYTES).read_to_end(&mut raw) {
        return e.kind() == ErrorKind::PermissionDenied;
    }
    let text = String::from_utf8_lossy(&raw);
    let base = file.parent().unwrap_or_else(|| Path::new("."));
    include_paths(&text).into_iter().any(|raw| {
        let path = match raw.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None if Path::new(&raw).is_absolute() => PathBuf::from(&raw),
            None => base.join(&raw),
        };
        config_chain_unreadable(&path, home, depth + 1)
    })
}

/// The `path` values of the `[include]` and `[includeIf "..."]` sections of one config file's text. An includeIf
/// condition is not evaluated: a target this process cannot read counts as unreadable whether or not git would
/// follow it, which only costs a run its identity, never a failure.
fn include_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_include = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest.split([']', ' ', '\t', '"']).next().unwrap_or("");
            in_include =
                name.eq_ignore_ascii_case("include") || name.eq_ignore_ascii_case("includeif");
            continue;
        }
        if !in_include {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("path") {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    paths.push(value.to_string());
                }
            }
        }
    }
    paths
}

/// `subprocess.run(argv, capture_output=True, timeout=timeout)`: stdin inherited, both streams read to their end
/// within the deadline, the child killed and reaped on a timeout.
pub fn run(argv: &[OsString], timeout: Duration) -> Ran {
    match run_capture(argv, &[], timeout) {
        Captured::Done {
            code,
            stdout,
            stderr,
        } => Ran::Done {
            ok: code == 0,
            stdout,
            stderr,
        },
        Captured::Spawn(_) | Captured::Timeout => Ran::Failed,
    }
}

/// How a `subprocess.run(argv, capture_output=True, timeout=timeout)` ended, with what Python's error text needs.
pub enum Captured {
    /// `returncode` (a signal as its negative number) and both streams.
    Done {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// The `OSError` the spawn raised.
    Spawn(std::io::Error),
    /// `TimeoutExpired`.
    Timeout,
}

/// [`run`] with the return code, the spawn error and the timeout kept apart (standup.py's herdr read names each).
pub fn run_capture(argv: &[OsString], envs: &[(&str, &str)], timeout: Duration) -> Captured {
    use std::os::unix::process::ExitStatusExt;
    let deadline = Instant::now().checked_add(timeout);
    let Some((program, args)) = argv.split_first() else {
        return Captured::Spawn(std::io::Error::from_raw_os_error(libc::ENOENT));
    };
    let mut command = Command::new(program);
    command.args(args).envs(envs.iter().copied());
    if is_git(program) && !envs.iter().any(|(k, _)| *k == "GIT_CONFIG_GLOBAL") {
        if let Some(home) = std::env::home_dir() {
            if global_gitconfig_unreadable(&home) {
                command.env("GIT_CONFIG_GLOBAL", "/dev/null");
            }
        }
    }
    let mut child = match command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Captured::Spawn(e),
    };
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        reader(out, tx.clone(), 0);
    }
    if let Some(err) = child.stderr.take() {
        reader(err, tx, 1);
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for _ in 0..2 {
        let left = deadline
            .map(|limit| limit.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::ZERO);
        match rx.recv_timeout(left) {
            Ok((0, buf)) => stdout = buf,
            Ok((_, buf)) => stderr = buf,
            Err(_) => {
                kill_group_and_reap(&mut child);
                return Captured::Timeout;
            }
        }
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status
                    .code()
                    .or_else(|| status.signal().map(|s| -s))
                    .unwrap_or(-1);
                return Captured::Done {
                    code,
                    stdout,
                    stderr,
                };
            }
            Ok(None) if deadline.is_some_and(|limit| Instant::now() < limit) => {
                std::thread::sleep(Duration::from_millis(2))
            }
            _ => {
                kill_group_and_reap(&mut child);
                return Captured::Timeout;
            }
        }
    }
}

/// `text=True`'s decode of a finished run: stdout then stderr, strict UTF-8 with universal newlines; `Err` is the
/// `UnicodeDecodeError` line.
pub fn texts(stdout: &[u8], stderr: &[u8]) -> Result<Vec<u32>, String> {
    let out = decode_strict(stdout)?;
    decode_strict(stderr)?;
    Ok(universal_newlines(&out))
}

/// `os.access(path, os.X_OK)`.
pub fn executable(path: &OsStr) -> bool {
    let Ok(c) = std::ffi::CString::new(path.as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

/// `os.uname().nodename`.
#[allow(clippy::unnecessary_cast)] // `c_char` is signed on some targets and `u8` on others
pub fn nodename() -> Vec<u8> {
    // SAFETY: utsname is plain data; uname fills it or fails without touching it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `u` is a valid, writable utsname.
    if unsafe { libc::uname(&mut u) } != 0 {
        return Vec::new();
    }
    u.nodename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect()
}

/// `os.path.dirname`.
pub fn dirname(p: &[u8]) -> &[u8] {
    let i = p.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
    let head = &p[..i];
    if !head.is_empty() && head.iter().any(|&c| c != b'/') {
        let end = head.iter().rposition(|&c| c != b'/').map_or(0, |e| e + 1);
        &head[..end]
    } else {
        head
    }
}

fn split(p: &[u8]) -> (&[u8], &[u8]) {
    let i = p.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
    (dirname(p), &p[i..])
}

fn os(p: &[u8]) -> &OsStr {
    OsStr::from_bytes(p)
}

/// `os.makedirs(name, mode, exist_ok=True)`: the missing parents with the default mode, the leaf with `mode`.
pub fn makedirs(name: &[u8], mode: u32) -> Result<(), String> {
    let (mut head, mut tail) = split(name);
    if tail.is_empty() {
        (head, tail) = split(head);
    }
    if !head.is_empty() && !tail.is_empty() && std::fs::metadata(os(head)).is_err() {
        match makedirs(head, 0o777) {
            Ok(()) => {}
            Err(line) if line.starts_with("FileExistsError") => {}
            Err(line) => return Err(line),
        }
        if tail == b"." {
            return Ok(());
        }
    }
    match std::fs::DirBuilder::new().mode(mode).create(os(name)) {
        Ok(()) => Ok(()),
        Err(_) if std::fs::metadata(os(name)).is_ok_and(|m| m.is_dir()) => Ok(()),
        Err(e) => Err(os_error_line(&e, os(name), None)),
    }
}

/// `os.open(path, O_CREAT | O_RDWR, 0o600)`.
pub fn open_lock(path: &OsStr) -> Result<std::fs::File, String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| os_error_line(&e, path, None))?;
    if !file
        .metadata()
        .map_err(|e| os_error_line(&e, path, None))?
        .is_file()
    {
        return Err(os_error_line(
            &std::io::Error::from_raw_os_error(libc::EINVAL),
            path,
            None,
        ));
    }
    Ok(file)
}

/// `os.path.abspath`: joined to the working directory and normalised (no symlink resolution).
fn abspath(p: &[u8]) -> Vec<u8> {
    let joined = if p.starts_with(b"/") {
        p.to_vec()
    } else {
        let mut cwd = std::env::current_dir()
            .map(|d| d.into_os_string().into_vec())
            .unwrap_or_default();
        cwd.push(b'/');
        cwd.extend_from_slice(p);
        cwd
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in joined.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let mut out = Vec::new();
    for part in parts {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}

fn random_name(attempt: u32) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
        ^ (u64::from(std::process::id()) << 32)
        ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut x = seed | 1;
    (0..8)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(ALPHABET[(x % ALPHABET.len() as u64) as usize])
        })
        .collect()
}

/// `save_state`'s file work: the folder (0700), a `.courier-` temp file (0600) holding `body`, `os.replace` onto
/// `path`. `Err` is the traceback's last line.
pub fn write_replace(path: &OsStr, body: &str) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_file() && !meta.file_type().is_dir() {
            return Err(os_error_line(
                &std::io::Error::from_raw_os_error(libc::EINVAL),
                path,
                None,
            ));
        }
    }
    let dir = dirname(path.as_bytes());
    let dir: &[u8] = if dir.is_empty() { &b"."[..] } else { dir };
    makedirs(dir, 0o700)?;
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        let mut name = dir.to_vec();
        name.extend_from_slice(format!("/.courier-{}", random_name(attempt)).as_bytes());
        let tmp = OsString::from_vec(abspath(&name));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&tmp)
        {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => return Err(os_error_line(&e, &tmp, None)),
        }
    };
    use std::io::Write;
    let wrote = file
        .write_all(body.as_bytes())
        .and_then(|()| file.flush())
        .and_then(|()| file.set_permissions(std::fs::Permissions::from_mode(0o600)))
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = wrote {
        #[expect(clippy::let_underscore_must_use, reason = "the first error is told")]
        let _ = std::fs::remove_file(&tmp);
        return Err(os_error_line(&e, &tmp, None));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        if e.raw_os_error() != Some(libc::EISDIR) {
            #[expect(clippy::let_underscore_must_use, reason = "the first error is told")]
            let _ = std::fs::remove_file(&tmp);
        }
        os_error_line(&e, &tmp, Some(path))
    })
}

/// A whole file's bytes, or `None` for the `OSError` courier.py catches.
pub fn read_file(path: &OsStr) -> Option<Vec<u8>> {
    read_regular_bounded(Path::new(path), MAX_FILE_BYTES, false).ok()
}

/// Milliseconds since the epoch: `VULPINE_COURIER_FIXED_TIME_MS` (the fixtures' frozen clock), else the wall clock.
/// `Err` is the traceback's last line for a value `int()` refuses.
pub fn now_ms() -> Result<i64, String> {
    match std::env::var_os("VULPINE_COURIER_FIXED_TIME_MS").filter(|v| !v.is_empty()) {
        Some(raw) => {
            let cps = surrogateescape(raw.as_bytes());
            let lit = crate::pyjson::py_int(&cps).ok_or_else(|| {
                format!(
                    "ValueError: invalid literal for int() with base 10: {}",
                    pyval::repr_cps(&cps)
                )
            })?;
            Ok(lit.parse::<i64>().unwrap_or(0))
        }
        None => Ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)),
    }
}

/// `datetime.isoformat(timespec="milliseconds")` in UTC with `Z`.
pub fn iso_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_errors_name_python_positions() {
        assert_eq!(
            decode_strict(b"ab\xff").unwrap_err(),
            "UnicodeDecodeError: 'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"
        );
        assert_eq!(
            decode_chunked(b"ab\xe2\x98", 8192).unwrap_err(),
            "UnicodeDecodeError: 'utf-8' codec can't decode bytes in position 0-1: unexpected end of data"
        );
        assert_eq!(
            decode_strict(b"ab\xe2\x98x").unwrap_err(),
            "UnicodeDecodeError: 'utf-8' codec can't decode bytes in position 2-3: invalid continuation byte"
        );
        assert_eq!(iso_ms(1_789_000_000_123), "2026-09-10T00:26:40.123Z");
        assert_eq!(dirname(b"a/b/c"), b"a/b");
        assert_eq!(dirname(b"/x"), b"/");
        assert_eq!(dirname(b"state.json"), b"");
    }

    fn scratch_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vh-gitcfg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unreadable_global_gitconfig_is_detected() {
        let home = scratch_home("denied");
        let cfg = home.join(".gitconfig");
        std::fs::write(&cfg, "[user]\n\tname = x\n").unwrap();
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root reads anything, so the denial cannot be made; the test then proves nothing
        let denied = global_gitconfig_unreadable(&home);
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        if std::fs::File::open(&cfg).is_ok() && !denied {
            assert!(
                !global_gitconfig_unreadable(&home),
                "readable stays in force"
            );
        }
        // SAFETY: geteuid takes nothing and cannot fail.
        let euid = unsafe { libc::geteuid() };
        assert!(denied || euid == 0);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn missing_or_readable_global_gitconfig_is_left_alone() {
        let home = scratch_home("fine");
        assert!(!global_gitconfig_unreadable(&home), "missing file");
        std::fs::write(home.join(".gitconfig"), "[user]\n").unwrap();
        assert!(!global_gitconfig_unreadable(&home), "readable file");
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn deny(path: &Path) -> bool {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root reads anything, so the denial cannot be made and the test then proves nothing
        std::fs::File::open(path).is_err()
    }

    #[test]
    fn unreadable_include_of_the_xdg_config_is_detected() {
        let home = scratch_home("xdg-include");
        let git_dir = home.join(".config/git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            git_dir.join("config"),
            "[core]\n\teditor = vi\n[include]\n\tpath = identity\n",
        )
        .unwrap();
        let identity = git_dir.join("identity");
        std::fs::write(&identity, "[user]\n\tname = x\n").unwrap();
        assert!(!home.join(".gitconfig").exists());
        assert!(
            !global_gitconfig_unreadable_in(&home, None, None),
            "readable"
        );
        let denied = deny(&identity);
        let seen = global_gitconfig_unreadable_in(&home, None, None);
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(seen || !denied, "the XDG config's include is unreadable");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn unreadable_xdg_config_home_and_explicit_global_are_detected() {
        let home = scratch_home("xdg-home");
        let xdg = home.join("xdg");
        std::fs::create_dir_all(xdg.join("git")).unwrap();
        let cfg = xdg.join("git/config");
        std::fs::write(&cfg, "[user]\n\tname = x\n").unwrap();
        assert!(!global_gitconfig_unreadable_in(&home, Some(&xdg), None));
        let denied = deny(&cfg);
        let by_xdg = global_gitconfig_unreadable_in(&home, Some(&xdg), None);
        // GIT_CONFIG_GLOBAL replaces both defaults: a named readable file hides the unreadable XDG one
        let named = home.join("named");
        std::fs::write(&named, "[user]\n").unwrap();
        let shadowed = global_gitconfig_unreadable_in(&home, Some(&xdg), Some(&named));
        let explicit = global_gitconfig_unreadable_in(&home, None, Some(&cfg));
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!((by_xdg && explicit) || !denied);
        assert!(!shadowed);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn include_chains_resolve_tilde_relative_and_stop_on_cycles() {
        let home = scratch_home("chain");
        let a = home.join(".gitconfig");
        std::fs::write(&a, "[includeIf \"gitdir:~/x/\"]\n\tpath = ~/b\n").unwrap();
        std::fs::write(home.join("b"), "[include]\n\tpath = .gitconfig\n").unwrap();
        assert!(
            !global_gitconfig_unreadable_in(&home, None, None),
            "a cycle ends"
        );
        std::fs::write(&a, "[user]\n\tname = x\n[include]\n\tpath = ~/missing\n").unwrap();
        assert!(
            !global_gitconfig_unreadable_in(&home, None, None),
            "missing include"
        );
        assert_eq!(
            include_paths("[Include]\n path = \"a b\"\n[alias]\n path = no\n"),
            vec!["a b".to_string()]
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_git_spawns_are_recognized() {
        assert!(is_git(OsStr::new("/usr/bin/git")));
        assert!(!is_git(OsStr::new("/usr/bin/gitk")));
        assert!(!is_git(OsStr::new("/usr/bin/env")));
    }
}
