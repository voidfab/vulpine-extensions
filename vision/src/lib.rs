//! vulpine-vision: "who is there?" for one camera, as a verb with a receipt. The usage lines call it `visionctl`.
//!
//! ```text
//! vulpine-vision describe --place backyard | --subject camera-1 | --camera acme_1 [--question Q] [--all]
//! vulpine-vision describe --event <frigate event id> [--clip [--clip-frames 8]]
//! vulpine-vision cameras                                  what the map knows
//! vulpine-vision frames --out DIR [--height 240] [--event ID --subject S | --subject S]
//! vulpine-vision change --place backyard [--events PREVIOUS CURRENT] [--source clean] [--mask-overlay]
//! vulpine-vision tag --camera C --family tag16h5 --ids 3,7 [--frames 3]
//! ```
//!
//! Two LAN hops: a still from Frigate (login, then `/api/<camera>/latest.jpg` or an event's snapshot) and one question
//! to an OpenAI-compatible vision model; the answer is one spoken sentence in a JSON receipt. Exit codes: 0 answered,
//! 1 bad arguments or an unknown camera, 2 the frame failed, 3 the model failed, 4 `tag` has no detector. The env
//! file (`~/.config/vulpine/frigate.env`) holds FRIGATE_URL, FRIGATE_USER, FRIGATE_PASSWORD, VISION_URL, VISION_MODEL
//! and VISION_API_KEY; the camera map is the home bridge's `home.json`.
//!
//! It replaced a Python script and keeps its behavior: argparse's algorithm, Python's `json` and urllib's errors are
//! vulpine-home's copies; `urllib.parse.urlsplit`'s host and port, `shutil.which`, `subprocess.run`'s errors,
//! `tempfile`'s folders and `os.path.expanduser` are here. The prog in usage lines stays `visionctl` and every
//! receipt keeps its shape: the gateway and the brain tools parse them. Documented differences: a crash's Python
//! traceback becomes its last line; `tag` carries no AprilTag detector (it answers `detector_unavailable`, exit 4,
//! as the Python does on a host without numpy and pupil_apriltags); a clip root is refused inside ANY git checkout
//! (a folder with `.git` at or above it), where the Python knew only its own.
//!
//! Hermetic mode, for tests: `VULPINE_VISIONCTL_FIXED_TIME_MS` starts a virtual clock (wall and monotonic)
//! that moves only by visionctl's own sleeps.

pub mod camera;
pub mod change;
mod cli;
pub mod clip;
pub mod frames;
pub mod help;
pub mod hops;
pub mod image;
pub mod look;
pub mod proc;
mod restream;
pub mod tag;
pub mod text;

pub use cli::run_main;

use std::io::Write;

use vulpine_helper_support::best_effort;
use vulpine_home::net::PyErr;
use vulpine_home::py;
use vulpine_home::pyjson::{self, Value};
use vulpine_home::pytime::Clock;

/// A Python call: its value, or the exception it raised.
pub type Py<T> = Result<T, PyErr>;

pub const DEFAULT_QUESTION: &str = "Who or what is there right now?";
pub const DEFAULT_FRIGATE_URL: &str = "http://127.0.0.1:5000";
pub const DEFAULT_VISION_URL: &str = "http://127.0.0.1:8080/v1";
pub const SYSTEM_PROMPT: &str = concat!(
    "You describe a single still frame from a home security camera for a voice assistant. ",
    "Answer in ONE short spoken sentence, plain words, no lists, no markdown. ",
    "Say who or what is visible (people, animals, vehicles, packages) and roughly where. ",
    "If nobody and nothing notable is there, say so and name the scene in a few words. ",
    "Never guess a person's name or identity."
);
/// Frigate reports a stalled RTSP camera at 0.0 fps (the gateway's STALLED_BELOW_FPS is the same line).
pub const STALLED_BELOW_FPS: f64 = 0.5;
/// An event snapshot bigger than this did not honour `height`; the thumbnail is fetched instead.
pub const EVENT_FRAME_MAX_BYTES: usize = 96 * 1024;
pub const MIN_TIMEOUT_S: f64 = 0.05;
pub const MAX_TIMEOUT_S: f64 = 600.0;

pub fn clamp_timeout(timeout: f64, default: f64) -> f64 {
    if !timeout.is_finite() || timeout <= 0.0 {
        default.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S)
    } else {
        timeout.clamp(MIN_TIMEOUT_S, MAX_TIMEOUT_S)
    }
}

/// The process: the clock and the import-time defaults (each `xdg_roots.tilde` reports a fall-back root once).
pub struct Ctx {
    pub clock: Clock,
    pub fixed_time: bool,
    pub default_env: String,
    pub default_map: String,
    pub ring_frames_dir: String,
    pub clip_root: String,
}

impl Ctx {
    pub fn from_env() -> Result<Ctx, String> {
        use vulpine_helper_support::roots::{self, Root};
        let default_env = roots::tilde(Root::Config, "frigate.env");
        let default_map = roots::tilde(Root::Config, "home.json");
        let ring_frames_dir = roots::tilde(Root::State, "ring-frames");
        let fixed = env_var("VULPINE_VISIONCTL_FIXED_TIME_MS").filter(|v| !v.is_empty());
        let fixed_time = fixed.is_some();
        let clock = Clock::new(fixed.as_deref()).map_err(|c| format!("ValueError: {}", c.0))?;
        let clip_root = roots::tilde(Root::State, "vision-clips");
        Ok(Ctx {
            clock,
            fixed_time,
            default_env,
            default_map,
            ring_frames_dir,
            clip_root,
        })
    }

    /// `int((time.monotonic() - started) * 1000)`.
    pub fn ms_since(&self, started: f64) -> i64 {
        ((self.clock.monotonic() - started) * 1000.0).trunc() as i64
    }
}

/// `isinstance(e, (urllib.error.URLError, OSError, ValueError))`: what every hop catches.
pub fn caught(e: &PyErr) -> bool {
    e.is_oserror() || e.is_value_error()
}

pub fn env_var(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// `os.path.join(a, b)` for a relative `b`.
pub fn path_join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        b.to_string()
    } else if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

fn passwd_dir(entry: *const libc::passwd) -> Option<String> {
    if entry.is_null() {
        return None;
    }
    // SAFETY: a non-null passwd entry from getpwnam/getpwuid, read before the next call.
    let ptr = unsafe { (*entry).pw_dir };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is non-null and points to a NUL-terminated directory path in the passwd entry.
    let dir = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Some(dir.to_string_lossy().into_owned())
}

/// `os.path.expanduser(path)` (posixpath, 3.9).
pub fn expanduser(path: &str) -> String {
    if !path.starts_with('~') {
        return path.to_string();
    }
    let i = path[1..].find('/').map_or(path.len(), |k| k + 1);
    let home = if i == 1 {
        match std::env::var_os("HOME") {
            Some(h) => Some(h.to_string_lossy().into_owned()),
            // SAFETY: getpwuid on our own uid.
            None => passwd_dir(unsafe { libc::getpwuid(libc::getuid()) }),
        }
    } else {
        let Ok(name) = std::ffi::CString::new(&path[1..i]) else {
            return path.to_string();
        };
        // SAFETY: getpwnam with an owned C string.
        passwd_dir(unsafe { libc::getpwnam(name.as_ptr()) })
    };
    let Some(home) = home else {
        return path.to_string();
    };
    let joined = format!("{}{}", home.trim_end_matches('/'), &path[i..]);
    if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    }
}

/// `str(pathlib.PurePosixPath(path))`: repeated and trailing slashes and `.` parts dropped, a leading `//` kept.
pub fn pure_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let lead = if path.starts_with("//") && !path.starts_with("///") {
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
    let joined = format!("{lead}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `text[:n]` by code points.
pub fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str(value)` as a Rust string (a lone surrogate becomes U+FFFD; no fixture carries one).
pub fn vstr(value: &Value) -> String {
    pyjson::lossy(&pyjson::py_str(value))
}

pub fn s(text: &str) -> Value {
    py::s(text)
}

pub fn opt(text: Option<&str>) -> Value {
    text.map_or(Value::Null, s)
}

/// A Python int from a normalised decimal literal (argparse's `type=int`).
pub fn int_lit(digits: &str) -> Value {
    Value::Int(digits.to_string())
}

/// The literal as an i64, saturating (no case passes an int past i64).
pub fn lit_i64(digits: &str) -> i64 {
    digits.parse::<i64>().unwrap_or_else(|_| {
        if digits.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// `row.get(key)` cloned (`None` for a missing key or a non-dict).
pub fn field(row: &Value, key: &str) -> Value {
    row.get(key).cloned().unwrap_or(Value::Null)
}

/// `print(json.dumps(value))`.
pub fn emit(value: &Value) {
    let mut out = std::io::stdout().lock();
    best_effort::said(out.write_all(pyjson::dumps(value, None).as_bytes()));
    best_effort::said(out.write_all(b"\n"));
    best_effort::said(out.flush());
}

/// An uncaught exception: the traceback's last line on stderr, exit 1.
pub fn crash(last_line: &str) -> i32 {
    best_effort::said(std::io::stdout().flush());
    eprintln!("Traceback (most recent call last):\n  (vulpine-vision port: no Python frames)\n{last_line}");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanduser_follows_posixpath() {
        assert_eq!(expanduser("/x/~"), "/x/~");
        assert_eq!(expanduser("~no_such_user_home/x"), "~no_such_user_home/x");
        assert_eq!(path_join("/a/", "b"), "/a/b");
        assert_eq!(path_join("/a", "b"), "/a/b");
        assert_eq!(cut("été", 2), "ét");
        assert_eq!(pure_path("a//b/./c/"), "a/b/c");
        assert_eq!(pure_path("///x"), "/x");
        assert_eq!(pure_path("//x"), "//x");
        assert_eq!(lit_i64("99999999999999999999"), i64::MAX);
        assert_eq!(clamp_timeout(f64::NAN, 10.0), 10.0);
        assert_eq!(clamp_timeout(f64::INFINITY, 10.0), 10.0);
        assert_eq!(clamp_timeout(-5.0, 10.0), 10.0);
        assert_eq!(clamp_timeout(0.0, 5.0), 5.0);
        assert_eq!(clamp_timeout(1e9, 10.0), MAX_TIMEOUT_S);
        assert_eq!(clamp_timeout(0.001, 10.0), MIN_TIMEOUT_S);
        assert_eq!(clamp_timeout(0.3, 10.0), 0.3);
    }
}
