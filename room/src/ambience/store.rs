//! The ambience book: one JSON record per play under `<state>/ambience/<id>.json`, written whole and
//! renamed into place. The serving process owns its record while it runs (state, heartbeat, the time left); a stop
//! is asked by creating `<id>.stop` beside it, so the two writers never race on one file. A record whose process is
//! gone, or whose heartbeat is stale, while its state still says it is running, reads as `lost`.

use std::path::{Path, PathBuf};

use crate::pyjson::{self, lossy, str_of, Value};
use vulpine_helper_support::best_effort;

/// A heartbeat older than this means the serving process is gone even when its pid was reused.
pub const HEARTBEAT_STALE_MS: u64 = 30_000;
/// Settled plays kept for `status` and the Admin before they are pruned.
pub const KEEP_SETTLED_MS: u64 = 24 * 60 * 60 * 1_000;
/// Settled plays listed at most.
pub const KEEP_SETTLED_ROWS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The serving process is up and has told the player; no fetch yet.
    Starting,
    Playing,
    /// A stop was asked: fading out.
    Stopping,
    /// Stopped on request (or replaced by another sound in the room).
    Stopped,
    /// The timer ran out and the sound faded away.
    Finished,
    /// The player never fetched, refused the stream, or a driver call failed.
    Failed,
    /// The player stopped fetching before the end (someone played something else, or it lost the stream).
    Interrupted,
    /// The serving process died (a reboot, a kill): the timer is gone, and the player stopped with its stream.
    Lost,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Playing => "playing",
            State::Stopping => "stopping",
            State::Stopped => "stopped",
            State::Finished => "finished",
            State::Failed => "failed",
            State::Interrupted => "interrupted",
            State::Lost => "lost",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "starting" => State::Starting,
            "playing" => State::Playing,
            "stopping" => State::Stopping,
            "stopped" => State::Stopped,
            "finished" => State::Finished,
            "failed" => State::Failed,
            "interrupted" => State::Interrupted,
            "lost" => State::Lost,
            _ => return None,
        })
    }

    /// Still running (a serving process should own it).
    pub fn active(self) -> bool {
        matches!(self, State::Starting | State::Playing | State::Stopping)
    }
}

/// One play.
#[derive(Debug, Clone, PartialEq)]
pub struct Play {
    pub id: String,
    pub room: String,
    pub sound: String,
    /// The ambience driver (`ha` or `upnp`).
    pub driver: String,
    /// The target the serving process drives (the room's row, or its UPnP twin); never printed.
    pub target: Value,
    pub duration_ms: u64,
    pub fade_s: u64,
    pub volume: i64,
    pub rate: u32,
    pub created_at_ms: u64,
    /// The player's first fetch.
    pub started_at_ms: Option<u64>,
    /// When the sound will have faded away (moves if the player paused).
    pub ends_at_ms: Option<u64>,
    pub state: State,
    pub pid: Option<u32>,
    pub heartbeat_ms: Option<u64>,
    pub settled_at_ms: Option<u64>,
    pub error: Option<String>,
    /// `asked` or `replaced`.
    pub stop_reason: Option<String>,
    /// The player was on someone else's content at the end, so it was left alone.
    pub handed_over: bool,
}

fn opt_u64(v: Option<u64>) -> Value {
    v.map_or(Value::Null, |n| Value::Int(n.to_string()))
}

fn opt_text(v: Option<&str>) -> Value {
    v.map_or(Value::Null, Value::str)
}

fn u64_of(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Int(digits) => digits.parse().ok(),
        _ => None,
    }
}

fn text_of(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Str(s) => Some(lossy(s)),
        _ => None,
    }
}

impl Play {
    pub fn to_value(&self) -> Value {
        Value::Dict(
            vec![
                ("id", Value::str(&self.id)),
                ("room", Value::str(&self.room)),
                ("sound", Value::str(&self.sound)),
                ("driver", Value::str(&self.driver)),
                ("target", self.target.clone()),
                ("duration_ms", opt_u64(Some(self.duration_ms))),
                ("fade_s", opt_u64(Some(self.fade_s))),
                ("volume", Value::int(self.volume)),
                ("rate", opt_u64(Some(u64::from(self.rate)))),
                ("created_at_ms", opt_u64(Some(self.created_at_ms))),
                ("started_at_ms", opt_u64(self.started_at_ms)),
                ("ends_at_ms", opt_u64(self.ends_at_ms)),
                ("state", Value::str(self.state.as_str())),
                ("pid", opt_u64(self.pid.map(u64::from))),
                ("heartbeat_ms", opt_u64(self.heartbeat_ms)),
                ("settled_at_ms", opt_u64(self.settled_at_ms)),
                ("error", opt_text(self.error.as_deref())),
                ("stop_reason", opt_text(self.stop_reason.as_deref())),
                ("handed_over", Value::Bool(self.handed_over)),
            ]
            .into_iter()
            .map(|(k, v)| (str_of(k), v))
            .collect(),
        )
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        Some(Play {
            id: text_of(v.get("id"))?,
            room: text_of(v.get("room"))?,
            sound: text_of(v.get("sound"))?,
            driver: text_of(v.get("driver"))?,
            target: v.get("target").cloned().unwrap_or(Value::Null),
            duration_ms: u64_of(v.get("duration_ms"))?,
            fade_s: u64_of(v.get("fade_s")).unwrap_or(0),
            volume: u64_of(v.get("volume"))
                .and_then(|n| i64::try_from(n).ok())
                .unwrap_or(0)
                .clamp(0, 100),
            rate: u64_of(v.get("rate"))
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&r| r > 0)
                .unwrap_or(48_000),
            created_at_ms: u64_of(v.get("created_at_ms"))?,
            started_at_ms: u64_of(v.get("started_at_ms")),
            ends_at_ms: u64_of(v.get("ends_at_ms")),
            state: State::parse(&text_of(v.get("state"))?)?,
            pid: u64_of(v.get("pid")).and_then(|n| u32::try_from(n).ok()),
            heartbeat_ms: u64_of(v.get("heartbeat_ms")),
            settled_at_ms: u64_of(v.get("settled_at_ms")),
            error: text_of(v.get("error")),
            stop_reason: text_of(v.get("stop_reason")),
            handed_over: v.get("handed_over").is_some_and(Value::truthy),
        })
    }

    /// Settle the record in `state` at `now_ms`.
    pub fn settle(&mut self, state: State, now_ms: u64) {
        self.state = state;
        self.settled_at_ms = Some(now_ms);
        self.pid = None;
    }

    /// The state as a reader should see it: an active record whose process is gone is `lost`.
    pub fn observed_state(&self, now_ms: u64, alive: impl Fn(u32) -> bool) -> State {
        if !self.state.active() {
            return self.state;
        }
        let process_gone = self.pid.is_some_and(|pid| !alive(pid));
        let heartbeat = self.heartbeat_ms.unwrap_or(self.created_at_ms);
        if process_gone || now_ms.saturating_sub(heartbeat) > HEARTBEAT_STALE_MS {
            State::Lost
        } else {
            self.state
        }
    }

    /// Whole seconds left, for an active play with a known end.
    pub fn remaining_s(&self, now_ms: u64) -> Option<u64> {
        self.ends_at_ms
            .map(|end| end.saturating_sub(now_ms).div_ceil(1_000))
    }
}

/// Wall-clock ms.
pub fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `kill(pid, 0)`: is the process there (EPERM counts as there).
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks the process; it sends nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The book's folder.
#[derive(Debug, Clone)]
pub struct Book {
    pub dir: PathBuf,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Book {
    pub fn new(state_dir: &str) -> Self {
        Self {
            dir: Path::new(state_dir).join("ambience"),
        }
    }

    fn record_path(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.json")))
    }

    pub fn stop_path(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.stop")))
    }

    pub fn write(&self, play: &Play) -> std::io::Result<()> {
        if !valid_id(&play.id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid ambience id",
            ));
        }
        let body = pyjson::dumps(&play.to_value(), Some(1)) + "\n";
        write_atomic_0600(&self.dir, &format!("{}.json", play.id), body.as_bytes())
    }

    pub fn read(&self, id: &str) -> Option<Play> {
        let bytes = read_regular_bounded(&self.record_path(id)?, 256 * 1024).ok()?;
        let value = pyjson::loads_bytes(&bytes).ok()?;
        Play::from_value(&value)
    }

    /// Every readable record, newest first.
    pub fn all(&self) -> Vec<Play> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut plays: Vec<Play> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.strip_suffix(".json")?;
                if id.starts_with('.') {
                    return None;
                }
                self.read(id)
            })
            .collect();
        plays.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then(b.id.cmp(&a.id)));
        plays
    }

    pub fn stop_asked(&self, id: &str) -> bool {
        self.stop_path(id)
            .is_some_and(|p| std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()))
    }

    pub fn ask_stop(&self, id: &str) -> std::io::Result<()> {
        self.ask_stop_with(id, "stop")
    }

    pub fn ask_stop_with(&self, id: &str, reason: &str) -> std::io::Result<()> {
        if !valid_id(id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid ambience id",
            ));
        }
        write_atomic_0600(
            &self.dir,
            &format!("{id}.stop"),
            format!("{reason}\n").as_bytes(),
        )
    }

    /// Drop settled records past `KEEP_SETTLED_MS` and their stop flags. Best effort.
    pub fn prune(&self, now_ms: u64) {
        for play in self.all() {
            let old = play
                .settled_at_ms
                .is_some_and(|at| now_ms.saturating_sub(at) > KEEP_SETTLED_MS);
            if old && !play.state.active() {
                if let Some(p) = self.record_path(&play.id) {
                    remove_quietly(&p);
                }
                if let Some(p) = self.stop_path(&play.id) {
                    remove_quietly(&p);
                }
            }
        }
    }
}

/// Remove a file the book owns; a file already gone is fine.
pub fn remove_quietly(path: &Path) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("roomctl ambience: could not remove {}: {e}", path.display());
        }
    }
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Read at most `limit` bytes from a regular file without following symlinks or blocking on FIFOs.
pub fn read_regular_bounded(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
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

/// Atomically write a 0600 file inside `dir` (owner-only 0700, no symlink follow).
pub fn write_atomic_0600(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid ambience file name",
        ));
    }
    std::fs::create_dir_all(dir)?;
    let dhandle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    if !dhandle.metadata()?.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "ambience dir is not a directory",
        ));
    }
    dhandle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        .and_then(|()| std::fs::rename(&tmp, dir.join(name)));
    if written.is_err() {
        best_effort::remove_file(&tmp);
    }
    written
}
