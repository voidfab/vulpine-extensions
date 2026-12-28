//! vulpine-home: Home Assistant from the command line, one verb and one JSON receipt at a time. The usage lines and
//! the receipts call the program `homectl`. The comments say "the gateway" for the program that runs these commands
//! and reads their output, "the brain" for the language model behind it, and "the Admin" for its settings app.
//!
//! ```text
//! homectl list | probe | subjects | aliases [--write] | recap [--since 3h]
//! homectl run [--replay TAP.jsonl]             the events-in contract, forever
//! homectl act --subject S --verb V [--value N]  verbs on subjects (contract 3): one receipt
//! homectl undo | restore                       the plan / the memory as a JSON array on stdin
//! homectl notify | notify-services             the companion app push and its service names
//! homectl init [--url U]                       propose home.json from the upstream
//! ```
//!
//! It replaced a Python script and keeps its behavior: argparse's algorithm (`argparse`), Python's
//! `json` (`pyjson`), urllib's and the hand-rolled websocket's errors (`net`), `datetime` (`pytime`), bug for bug.
//! The documented difference is a crash: the Python traceback becomes its last line. The prog, the hello line's
//! `adapter` and every receipt still say `homectl` (the gateway parses them).
//!
//! Hermetic mode, for tests: `VULPINE_HOMECTL_FIXED_TIME_MS` starts a virtual clock (wall and monotonic) that
//! moves only by homectl's own sleeps; `VULPINE_HOMECTL_RADIO_HOSTS` / `VULPINE_HOMECTL_RADIO_SCHEME` stand in for
//! the station directory's DNS round robin and its https.

pub mod act;
pub mod argparse;
pub mod best_effort;
pub mod camera_map;
pub mod casefold;
pub mod cmds;
pub mod confirm_proof;
pub mod float_cast;
pub mod group;
pub mod guard;
pub mod ha;
pub mod help;
pub mod home;
pub mod isodate;
pub mod media_control;
pub mod mqtt;
pub mod net;
pub mod py;
pub use vulpine_pyjson::pyjson;
pub mod pytime;
pub mod radio;
pub mod recap;
pub mod resolve;
pub mod run;
pub mod sources;
pub mod tv_feature;
pub use vulpine_pyjson::unicode;
mod ws;

use std::io::Write;

use net::PyErr;
use pyjson::{lossy, Value};
use vulpine_helper_support::roots::{self, Root};

/// An uncaught Python exception's last traceback line (the crash cases compare only it).
#[derive(Debug)]
pub struct Crash(pub String);

impl From<Crash> for PyErr {
    fn from(c: Crash) -> PyErr {
        match c.0.split_once(": ") {
            Some((name, msg)) => PyErr::new(name, msg),
            None => PyErr::new(&c.0, ""),
        }
    }
}

pub const DEFAULT_URL: &str = "http://127.0.0.1:8123";

/// The process: its environment (which `load_env_file` fills), the clock and the import-time defaults.
pub struct Ctx {
    env: Vec<(String, String)>,
    pub clock: pytime::Clock,
    pub home_dir: String,
    pub map_file: String,
    pub token_file: String,
    pub ring_frames_dir: String,
}

impl Ctx {
    pub fn env(&self, name: &str) -> Option<String> {
        self.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }

    /// `os.environ.setdefault(key, value)`.
    pub fn setdefault(&mut self, key: &str, value: &str) {
        if self.env(key).is_none() {
            self.env.push((key.to_string(), value.to_string()));
        }
    }

    /// `os.path.expanduser(path)`.
    pub fn expanduser(&self, path: &str) -> String {
        if !path.starts_with('~') {
            return path.to_string();
        }
        let cut = path[1..].find('/').map_or(path.len(), |i| i + 1);
        let user = &path[1..cut];
        let base = if user.is_empty() {
            match self.env("HOME") {
                Some(h) => h,
                None => return path.to_string(),
            }
        } else {
            match home_of(user) {
                Some(h) => h,
                None => return path.to_string(),
            }
        };
        let joined = format!("{}{}", base.trim_end_matches('/'), &path[cut..]);
        if joined.is_empty() {
            "/".to_string()
        } else {
            joined
        }
    }
}

fn home_of(user: &str) -> Option<String> {
    let name = std::ffi::CString::new(user).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or null.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        if pw.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// `str.splitlines()`.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\x0b'
                | '\x0c'
                | '\r'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if boundary {
            lines.push(&text[start..i]);
            let mut next = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = chars.peek() {
                    chars.next();
                    next = j + 1;
                }
            }
            start = next;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `KEY=value` lines into the environment, never over a set variable.
pub fn load_env_file(ctx: &mut Ctx, path: &str) -> Result<(), PyErr> {
    if std::fs::metadata(path).is_err() {
        return Ok(());
    }
    let text = lossy(&home::read_text(path)?);
    for line in splitlines(&text) {
        let line = py::strip(line);
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((&line, ""));
        let value = py::strip(value);
        ctx.setdefault(&py::strip(key), value.trim_matches('"'));
    }
    Ok(())
}

/// `home["upstream"]`.
pub fn upstream(home: &Value) -> Result<Value, PyErr> {
    py::index(home, "upstream").cloned()
}

/// `home["upstream"].get("url", DEFAULT_URL)` as the string the clients take.
pub fn upstream_url(home: &Value) -> Result<String, PyErr> {
    let up = upstream(home)?;
    match py::get(&up, "url")? {
        None => Ok(DEFAULT_URL.to_string()),
        Some(Value::Str(t)) => Ok(lossy(t)),
        Some(other) => Err(py::attr_error(other, "rstrip")),
    }
}

/// `token_for(home)`: `$HA_LONG_LIVED_TOKEN` (after the token file's lines), or the file's one bare line.
pub fn token_for(ctx: &mut Ctx, home: &Value) -> Result<String, PyErr> {
    let up = upstream(home)?;
    let raw = match py::get(&up, "token_file")? {
        None => ctx.token_file.clone(),
        Some(Value::Str(t)) => lossy(t),
        Some(other) => {
            return Err(py::type_error(format!(
                "expected str, bytes or os.PathLike object, not {}",
                other.type_name()
            )));
        }
    };
    let token_file = home::pure_path(&ctx.expanduser(&raw));
    load_env_file(ctx, &token_file)?;
    let mut token = ctx.env("HA_LONG_LIVED_TOKEN").unwrap_or_default();
    if token.is_empty() && std::fs::metadata(&token_file).is_ok() {
        let whole = py::strip(&lossy(&home::read_text(&token_file)?));
        if !whole.is_empty() && !whole.contains('=') && !whole.contains('\n') {
            token = whole;
        }
    }
    if token.is_empty() {
        let row = py::dict(vec![
            ("ok", Value::Bool(false)),
            (
                "error",
                py::s(&format!(
                    "no HA_LONG_LIVED_TOKEN in the environment or {token_file}"
                )),
            ),
        ]);
        return Err(py::system_exit(pyjson::dumps(&row, None)));
    }
    Ok(token)
}

/// `print(text)`, flushed (the events-in contract is read line by line).
pub fn print(text: &str) -> Result<(), PyErr> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())
        .and_then(|_| out.write_all(b"\n"))
        .and_then(|_| out.flush())
        .map_err(|e| net::os_err(&e))
}

/// `json.dumps(value, indent=None|1)`.
pub fn dumps(value: &Value, indent: Option<usize>) -> String {
    pyjson::dumps(value, indent)
}

/// `json.dumps(value, separators=(",", ":"))`.
pub fn dumps_compact(value: &Value) -> String {
    let mut out = String::new();
    pyjson::dump_compact(&mut out, value);
    out
}

fn report(err: &PyErr) -> i32 {
    if err.name == "SystemExit" {
        eprintln!("{}", err.msg);
    } else {
        eprintln!(
            "Traceback (most recent call last):\n  (vulpine-home port: no Python frames)\n{}",
            err.last_line()
        );
    }
    1
}

/// The whole tool: argv (without the program name) -> the exit code. Output goes to the process's stdout/stderr.
pub fn run_main(args: &[String]) -> i32 {
    let env: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let fixed = env
        .iter()
        .find(|(k, _)| k == "VULPINE_HOMECTL_FIXED_TIME_MS")
        .map(|(_, v)| v.clone());
    let clock = match pytime::Clock::new(fixed.as_deref()) {
        Ok(c) => c,
        Err(crash) => return report(&crash.into()),
    };
    let home_dir = env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v.clone())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| ".".to_string());
    let home_path = std::path::Path::new(&home_dir);
    let default_map = roots::path_in(home_path, Root::Config, "home.json")
        .to_string_lossy()
        .into_owned();
    let mut ctx = Ctx {
        env,
        clock,
        home_dir: home_dir.clone(),
        map_file: String::new(),
        token_file: roots::tilde(Root::Config, "room-speaker.env"),
        ring_frames_dir: String::new(),
    };
    let map_file = ctx.env("VULPINE_HOME_FILE").unwrap_or(default_map);
    ctx.map_file = home::pure_path(&map_file);
    ctx.ring_frames_dir = roots::tilde(Root::State, "ring-frames");
    match cmds::dispatch(&mut ctx, args) {
        Ok(code) => code,
        Err(err) => report(&err),
    }
}
