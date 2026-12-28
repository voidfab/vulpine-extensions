//! The tools visionctl runs (macOS `sips`, `ffmpeg`): `shutil.which`, `subprocess.run(..., capture_output=True,
//! timeout=...)` with its two errors' text, and `tempfile.TemporaryDirectory(prefix=...)`.

use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use vulpine_helper_support::best_effort;
use vulpine_home::net::{file_err, random_bytes, PyErr};
use vulpine_home::pyjson::{float_repr, repr_str, str_of};

/// `shutil.which(name)` (3.9): the first PATH entry where the joined name exists, is executable and is no folder.
pub fn which(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH").map_or_else(
        || "/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
        |p| p.to_string_lossy().into_owned(),
    );
    let mut seen: Vec<String> = Vec::new();
    for dir in path.split(':') {
        if seen.iter().any(|d| d == dir) {
            continue;
        }
        seen.push(dir.to_string());
        let candidate = crate::path_join(dir, name);
        let Ok(c_path) = std::ffi::CString::new(candidate.clone()) else {
            continue;
        };
        let meta = std::fs::metadata(&candidate);
        // SAFETY: access(2) with an owned C string.
        let executable = unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0;
        if meta.is_ok_and(|m| !m.is_dir()) && executable {
            return Some(candidate);
        }
    }
    None
}

/// `repr(list_of_str)`.
pub fn list_repr(argv: &[String]) -> String {
    let items: Vec<String> = argv.iter().map(|a| repr_str(&str_of(a))).collect();
    format!("[{}]", items.join(", "))
}

/// What `subprocess.run` gave back: the exit code and both streams.
pub struct Ran {
    pub code: i32,
    pub stderr: Vec<u8>,
}

/// `subprocess.run(argv, capture_output=True, timeout=timeout)`; with `check`, a non-zero exit is the
/// CalledProcessError. A spawn failure is the OSError naming the program; a run past `timeout` is TimeoutExpired.
pub fn run(argv: &[String], timeout: f64, check: bool) -> Result<Ran, PyErr> {
    let Some((program, args)) = argv.split_first() else {
        return Err(PyErr::new("ValueError", "empty argv"));
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| file_err(&e, program))?;
    const STDERR_CAP: usize = 256 * 1024;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        if let Some(pipe) = out.as_mut() {
            let mut sink = [0u8; 4096];
            while matches!(pipe.read(&mut sink), Ok(n) if n > 0) {}
        }
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = err.as_mut() {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let room = STDERR_CAP.saturating_sub(buf.len());
                if room > 0 {
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
        buf
    });
    let effective_timeout = crate::clamp_timeout(timeout, 30.0);
    let deadline = Duration::try_from_secs_f64(effective_timeout)
        .ok()
        .and_then(|d| Instant::now().checked_add(d))
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                best_effort::note("stop the child", child.kill());
                best_effort::note("reap the child", child.wait());
                best_effort::joined("join the thread", out_reader.join());
                best_effort::joined("join the thread", err_reader.join());
                return Err(file_err(&e, program));
            }
        }
        if Instant::now() >= deadline {
            best_effort::note("stop the child", child.kill());
            best_effort::note("reap the child", child.wait());
            best_effort::joined("join the thread", out_reader.join());
            best_effort::joined("join the thread", err_reader.join());
            return Err(PyErr::in_module(
                "subprocess",
                "TimeoutExpired",
                format!(
                    "Command '{}' timed out after {} seconds",
                    list_repr(argv),
                    float_repr(effective_timeout)
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    best_effort::joined("join the thread", out_reader.join());
    let stderr = err_reader.join().unwrap_or_default();
    let code = status.code().unwrap_or(-1);
    if check && code != 0 {
        return Err(PyErr::in_module(
            "subprocess",
            "CalledProcessError",
            format!(
                "Command '{}' returned non-zero exit status {code}.",
                list_repr(argv)
            ),
        ));
    }
    Ok(Ran { code, stderr })
}

/// `isinstance(e, (OSError, subprocess.SubprocessError))`.
pub fn tool_failed(e: &PyErr) -> bool {
    e.is_oserror() || matches!(e.name.as_str(), "CalledProcessError" | "TimeoutExpired")
}

/// `tempfile.TemporaryDirectory(prefix=prefix)`: an owner-only folder in the temp root, removed when dropped.
pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Result<TempDir, PyErr> {
        const NAMES: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
        let base = std::env::temp_dir();
        for _ in 0..100 {
            let name: String = random_bytes(8)?
                .iter()
                .map(|b| NAMES[usize::from(*b) % NAMES.len()] as char)
                .collect();
            let path = base.join(format!("{prefix}{name}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(TempDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(file_err(&e, &path.to_string_lossy())),
            }
        }
        Err(PyErr::new(
            "FileExistsError",
            "[Errno 17] No usable temporary directory name found",
        ))
    }

    pub fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        best_effort::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_like_subprocess() {
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 3".to_string(),
        ];
        let err = run(&argv, 10.0, true).err().unwrap();
        assert_eq!(
            err.msg,
            "Command '['/bin/sh', '-c', 'exit 3']' returned non-zero exit status 3."
        );
        assert!(tool_failed(&err));
        assert_eq!(run(&argv, 10.0, false).unwrap().code, 3);
        let missing = run(&["/no/such/tool".to_string()], 1.0, true)
            .err()
            .unwrap();
        assert_eq!(missing.name, "FileNotFoundError");
        assert!(missing.msg.ends_with(": '/no/such/tool'"));
        let slow = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 5".to_string(),
        ];
        let timed = run(&slow, 0.05, true).err().unwrap();
        assert_eq!(timed.name, "TimeoutExpired");
        assert!(tool_failed(&timed));
    }
}
