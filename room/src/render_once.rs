//! One render of a line for every room that says it.
//!
//! The gateway runs one `vulpine-room speak` per room, so a line routed to three rooms asked the TTS server for the
//! same speech three times. The server streams one generation at a time, so the second room started a whole render
//! after the first and the third after that.
//! Here the processes share the render through files under the state folder:
//!
//! - The first process to ask (`<key>.lock`, created exclusively, holds its pid) renders and writes every block it
//!   reads into `<key>.part`; at the end of the speech it renames that to `<key>.pcm` and removes the lock.
//! - A process that finds the lock follows the leader: it reads `<key>.part` as it grows, and ends where the leader
//!   ended. A leader that dies, or ends with no audio, leaves no `.pcm`: a follower that has read nothing renders the
//!   line itself.
//! - A process that finds a fresh `<key>.pcm` (rendered within [`TTL`]) replays it.
//!
//! The key is the server and the exact request body (words, voice, mood, sampler), so only an identical request is
//! shared. The folder is the operator's own (0700); a `.pcm` older than [`TTL`] is removed by the next process.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::net::{PyErr, Response};
use vulpine_helper_support::best_effort;

/// How long a finished render is replayed for another room.
pub const TTL: Duration = Duration::from_secs(60);
/// A follower's poll while the leader's file has no new bytes.
const POLL: Duration = Duration::from_millis(20);
/// The longest a follower waits on a leader that writes nothing (the speech request's own timeout).
const STALL: Duration = Duration::from_secs(120);
/// A lock or a part file this old with no live leader is swept.
const ORPHAN: Duration = Duration::from_secs(600);

/// The receipt's `reason` when the voice sent nothing for the line stall bound after its first
/// audio. The gateway bounds its own session lines the same way (`[tts] line_stall_ms`, tts_line_guard.rs); a room
/// line goes to the TTS server directly, so it carries its own bound (rooms.json `tts.line_stall_ms`).
pub const TTS_LINE_STALLED: &str = "tts_line_stalled";

/// The error a stalled line ends with: a `TimeoutError` (an OSError, so every caller's render-failed path takes it)
/// whose message starts with [`TTS_LINE_STALLED`].
pub fn stall_error(stall: Duration) -> PyErr {
    PyErr::new(
        "TimeoutError",
        format!(
            "{TTS_LINE_STALLED}: the voice sent nothing for {} ms mid-line",
            stall.as_millis()
        ),
    )
}

/// Whether `e` is [`stall_error`]'s.
pub fn is_stall(e: &PyErr) -> bool {
    e.name == "TimeoutError" && e.msg.starts_with(TTS_LINE_STALLED)
}

/// The receipt's `reason` when the voice sent no audio at all within rooms.json
/// `tts.first_byte_ms` (default 20000). The TTS server renders one line at a time, so a first byte can wait behind
/// another line's render; this bound is how long a room line is willing to wait for that.
pub const TTS_FIRST_BYTE_STALLED: &str = "tts_first_byte_stalled";

/// The error a line with no first audio ends with: a `TimeoutError` whose message starts with
/// [`TTS_FIRST_BYTE_STALLED`].
pub fn first_byte_error(bound: Duration) -> PyErr {
    PyErr::new(
        "TimeoutError",
        format!(
            "{TTS_FIRST_BYTE_STALLED}: the voice sent no audio within {} ms",
            bound.as_millis()
        ),
    )
}

/// Whether `e` is [`first_byte_error`]'s.
pub fn is_first_byte_stall(e: &PyErr) -> bool {
    e.name == "TimeoutError" && e.msg.starts_with(TTS_FIRST_BYTE_STALLED)
}

/// The typed `reason` a stalled speech's error carries: [`TTS_LINE_STALLED`] or [`TTS_FIRST_BYTE_STALLED`].
pub fn stall_reason(e: &PyErr) -> Option<&'static str> {
    if is_stall(e) {
        Some(TTS_LINE_STALLED)
    } else if is_first_byte_stall(e) {
        Some(TTS_FIRST_BYTE_STALLED)
    } else {
        None
    }
}

/// How this process came by the speech (the receipt's `render_shared`; a leader writes none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// It rendered (or renders) the line itself.
    Leader,
    /// It reads another process's render as it lands.
    Follow,
    /// It replays a finished render.
    Replay,
}

impl Role {
    pub fn receipt_word(self) -> Option<&'static str> {
        match self {
            Role::Leader => None,
            Role::Follow => Some("follow"),
            Role::Replay => Some("replay"),
        }
    }
}

/// The speech's PCM, from the server or from another process's render of the same request.
pub struct Speech {
    source: Source,
    role: Role,
    /// The line stall bound, armed at the first audio ([`Speech::with_stall`]); before it, the request's own
    /// timeout holds (the server renders one line at a time, so a first byte can wait behind another line).
    stall: Option<Duration>,
    heard: bool,
    /// The first-byte bound and when the request started; before the first audio every read waits at most what
    /// is left of it ([`Speech::with_first_byte`]).
    first_byte: Option<(Duration, Instant)>,
}

enum Source {
    Live {
        response: Response,
        tee: Option<Tee>,
    },
    Shared {
        follower: Follower,
        /// Opens the request at the server when the leader leaves nothing to follow.
        fallback: Option<Box<dyn FnOnce() -> Result<Response, PyErr> + Send>>,
    },
}

impl Speech {
    pub fn role(&self) -> Role {
        self.role
    }

    /// Ends the speech with [`stall_error`] when no audio comes for `stall` after its first block (`None`: no bound).
    pub fn with_stall(mut self, stall: Option<Duration>) -> Self {
        self.stall = stall;
        self
    }

    /// No audio within `bound` of `started` ends the speech with [`first_byte_error`] (`None`: only the speech
    /// request's own 120 s timeout holds).
    pub fn with_first_byte(mut self, bound: Option<Duration>, started: Instant) -> Self {
        self.first_byte = bound.map(|b| (b, started));
        self
    }

    /// What is left of the first-byte bound, `None` once the first audio came or when no bound is set.
    fn first_byte_left(&self) -> Option<Duration> {
        let (bound, started) = self.first_byte.filter(|_| !self.heard)?;
        Some(bound.saturating_sub(started.elapsed()))
    }

    /// Up to `amt` bytes; empty at the end of the speech; [`stall_error`] when the voice stalls mid-line,
    /// [`first_byte_error`] when it never starts.
    pub fn read(&mut self, amt: usize) -> Result<Vec<u8>, PyErr> {
        let armed = self.heard;
        if let Some(left) = self.first_byte_left() {
            let left = left.max(Duration::from_millis(1));
            match &mut self.source {
                Source::Live { response, .. } => response.set_read_timeout(left),
                Source::Shared { follower, .. } => follower.stall = left,
            }
        }
        let chunk = self.read_inner(amt);
        if let (Err(e), Some((bound, _)), false) = (&chunk, self.first_byte, armed) {
            if e.name == "timeout" || is_first_byte_stall(e) {
                return Err(first_byte_error(bound));
            }
        }
        match (&chunk, self.stall) {
            (Ok(bytes), stall) if !bytes.is_empty() && !self.heard => {
                // the first audio: the first-byte bound ends; the line stall bound (or the request's own) takes over
                self.heard = true;
                let stall = stall.unwrap_or(STALL);
                match &mut self.source {
                    Source::Live { response, .. } => response.set_read_timeout(stall),
                    Source::Shared { follower, .. } => follower.stall = stall,
                }
            }
            (Err(e), Some(stall))
                if armed && (e.name == "timeout" || e.msg.contains("ended early")) =>
            {
                let stalled = match &self.source {
                    Source::Live { .. } => e.name == "timeout",
                    Source::Shared { follower, .. } => follower.last_bytes.elapsed() >= stall,
                };
                if stalled {
                    return Err(stall_error(stall));
                }
            }
            _ => {}
        }
        chunk
    }

    fn read_inner(&mut self, amt: usize) -> Result<Vec<u8>, PyErr> {
        loop {
            match &mut self.source {
                Source::Live { response, tee } => {
                    let chunk = response.read(amt);
                    if let Some(tee) = tee.as_mut() {
                        match &chunk {
                            Ok(bytes) if bytes.is_empty() => tee.finish(),
                            Ok(bytes) => tee.write(bytes),
                            Err(_) => tee.abandon(),
                        }
                    }
                    return chunk;
                }
                Source::Shared { follower, fallback } => match follower.read(amt) {
                    Followed::Bytes(bytes) => return Ok(bytes),
                    Followed::End => return Ok(Vec::new()),
                    Followed::Lost if follower.delivered == 0 => {
                        // A leader that wrote nothing for the whole first-byte bound has used it up
                        if let Some((bound, started)) = self.first_byte.filter(|_| !self.heard) {
                            if started.elapsed() >= bound {
                                return Err(first_byte_error(bound));
                            }
                        }
                        let open = fallback.take().ok_or_else(|| lost("no fallback left"))?;
                        let response = open()?;
                        if let Some(left) = self.first_byte_left() {
                            response.set_read_timeout(left.max(Duration::from_millis(1)));
                        }
                        self.source = Source::Live {
                            response,
                            tee: None,
                        };
                        self.role = Role::Leader;
                    }
                    Followed::Lost => return Err(lost("the shared render ended early")),
                },
            }
        }
    }

    pub fn read_all(&mut self) -> Result<Vec<u8>, PyErr> {
        let mut all = Vec::new();
        loop {
            // Block-sized reads, so the line stall bound arms at the first block, not after 64 KiB.
            let chunk = self.read(4_800)?;
            if chunk.is_empty() {
                return Ok(all);
            }
            if all.len().saturating_add(chunk.len()) > crate::byte_range::MAX_WAV_BYTES {
                return Err(lost("speech stream exceeds maximum size"));
            }
            all.extend(chunk);
        }
    }
}

fn lost(why: &str) -> PyErr {
    PyErr::new("OSError", format!("render_once: {why}"))
}

/// Opens the speech for `body` at `server`: shared through `dir` when another process renders or rendered the same
/// request, else from `open_live` (this process then leads, when `dir` is usable). `dir` `None` never shares.
pub fn open(
    dir: Option<&Path>,
    server: &str,
    body: &[u8],
    open_live: impl Fn() -> Result<Response, PyErr> + Send + 'static,
) -> Result<Speech, PyErr> {
    let Some(files) = dir.and_then(|dir| Files::new(dir, server, body)) else {
        return live(open_live(), None);
    };
    files.sweep();
    for _ in 0..3 {
        if let Some(follower) = Follower::replay(&files) {
            return Ok(shared(follower, Role::Replay, open_live));
        }
        match files.take_lock() {
            Ok(()) => {
                let tee = Tee::start(files);
                return live(open_live(), tee);
            }
            Err(Held::ByLive) => match Follower::follow(&files) {
                Some(follower) => return Ok(shared(follower, Role::Follow, open_live)),
                None => continue,
            },
            Err(Held::Stale) => files.clear_stale(),
            Err(Held::Unusable) => break,
        }
    }
    live(open_live(), None)
}

fn live(response: Result<Response, PyErr>, tee: Option<Tee>) -> Result<Speech, PyErr> {
    match response {
        Ok(response) => Ok(Speech {
            source: Source::Live { response, tee },
            role: Role::Leader,
            stall: None,
            heard: false,
            first_byte: None,
        }),
        Err(e) => {
            if let Some(tee) = tee {
                tee.abandon_now();
            }
            Err(e)
        }
    }
}

fn shared(
    follower: Follower,
    role: Role,
    open_live: impl Fn() -> Result<Response, PyErr> + Send + 'static,
) -> Speech {
    Speech {
        source: Source::Shared {
            follower,
            fallback: Some(Box::new(open_live)),
        },
        role,
        stall: None,
        heard: false,
        first_byte: None,
    }
}

/// The three files of one request.
#[derive(Debug, Clone)]
struct Files {
    lock: PathBuf,
    part: PathBuf,
    pcm: PathBuf,
    dir: PathBuf,
}

enum Held {
    ByLive,
    Stale,
    Unusable,
}

impl Files {
    fn new(dir: &Path, server: &str, body: &[u8]) -> Option<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .ok()?;
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
            .ok()?;
        if !handle.metadata().ok()?.is_dir() {
            return None;
        }
        let key = key(server, body);
        Some(Self {
            lock: dir.join(format!("{key}.lock")),
            part: dir.join(format!("{key}.part")),
            pcm: dir.join(format!("{key}.pcm")),
            dir: dir.to_path_buf(),
        })
    }

    fn take_lock(&self) -> Result<(), Held> {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.lock)
        {
            Ok(mut file) => {
                best_effort::note("write the lock", write!(file, "{}", std::process::id()));
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if leader_alive(&self.lock) {
                    Err(Held::ByLive)
                } else {
                    Err(Held::Stale)
                }
            }
            Err(_) => Err(Held::Unusable),
        }
    }

    fn clear_stale(&self) {
        best_effort::remove_file(&self.part);
        best_effort::remove_file(&self.lock);
    }

    /// Removes finished renders past [`TTL`] and a dead leader's leftovers past [`ORPHAN`].
    fn sweep(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .unwrap_or_default();
            match path.extension().and_then(|e| e.to_str()) {
                Some("pcm") if age > TTL => {
                    best_effort::remove_file(&path);
                }
                Some("lock") if age > ORPHAN && !leader_alive(&path) => {
                    best_effort::remove_file(path.with_extension("part"));
                    best_effort::remove_file(&path);
                }
                _ => {}
            }
        }
    }
}

/// The request's key: two FNV-1a 64 hashes (different offset bases) of the server and the body, as 32 hex digits.
fn key(server: &str, body: &[u8]) -> String {
    fn fnv(seed: u64, parts: &[&[u8]]) -> u64 {
        let mut hash = seed;
        for part in parts {
            for byte in part.iter().chain(&[0xff]) {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
        hash
    }
    let parts: [&[u8]; 2] = [server.as_bytes(), body];
    format!(
        "{:016x}{:016x}",
        fnv(0xcbf2_9ce4_8422_2325, &parts),
        fnv(0x6c62_272e_07bb_0142, &parts)
    )
}

fn leader_pid(lock: &Path) -> Option<i32> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(lock)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(64).read_to_end(&mut buf).ok()?;
    std::str::from_utf8(&buf).ok()?.trim().parse().ok()
}

/// Is the process that holds `lock` running? A lock just created may not have its pid written yet: it counts as
/// live while it is young.
fn leader_alive(lock: &Path) -> bool {
    match leader_pid(lock) {
        Some(pid) if pid > 0 => {
            // SAFETY: kill with signal 0 sends nothing; it only asks whether the pid exists.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        _ => fs::symlink_metadata(lock)
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < Duration::from_secs(2)),
    }
}

/// The leader's copy of what it reads from the server.
struct Tee {
    files: Files,
    part: Option<File>,
    written: usize,
}

impl Tee {
    fn start(files: Files) -> Option<Self> {
        let part = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&files.part)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file()));
        match part {
            Some(part) => Some(Self {
                files,
                part: Some(part),
                written: 0,
            }),
            None => {
                best_effort::remove_file(&files.lock);
                None
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        if self.written.saturating_add(bytes.len()) > crate::byte_range::MAX_WAV_BYTES {
            self.abandon();
            return;
        }
        let ok = self
            .part
            .as_mut()
            .is_some_and(|part| part.write_all(bytes).is_ok());
        if ok {
            self.written += bytes.len();
        } else {
            self.abandon();
        }
    }

    /// The speech ended: a render with audio becomes the replayable `.pcm`; an empty one is not kept.
    fn finish(&mut self) {
        let Some(part) = self.part.take() else {
            return;
        };
        drop(part);
        if self.written == 0 || fs::rename(&self.files.part, &self.files.pcm).is_err() {
            best_effort::remove_file(&self.files.part);
        }
        best_effort::remove_file(&self.files.lock);
    }

    /// The speech failed: followers that read nothing render it themselves.
    fn abandon(&mut self) {
        if self.part.take().is_some() {
            best_effort::remove_file(&self.files.part);
            best_effort::remove_file(&self.files.lock);
        }
    }

    fn abandon_now(mut self) {
        self.abandon();
    }
}

impl Drop for Tee {
    fn drop(&mut self) {
        // Dropped before the end of the speech (a player that stopped fetching): what was read is not the whole line.
        self.abandon();
    }
}

enum Followed {
    Bytes(Vec<u8>),
    End,
    /// The leader left no finished render.
    Lost,
}

/// Reads another process's render: a finished `.pcm`, or the leader's growing `.part`.
struct Follower {
    file: File,
    files: Files,
    /// The file is the finished render: its end is the speech's end.
    finished: bool,
    delivered: usize,
    last_bytes: Instant,
    /// How long a leader may write nothing ([`STALL`], or the line stall bound once audio came).
    stall: Duration,
}

impl Follower {
    fn open_regular(path: &Path) -> Option<(File, fs::Metadata)> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        meta.is_file().then_some((file, meta))
    }

    fn replay(files: &Files) -> Option<Self> {
        let (file, meta) = Self::open_regular(&files.pcm)?;
        let fresh = meta
            .modified()
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age <= TTL);
        fresh.then(|| Self::over(file, files, true))
    }

    /// Opens the leader's part file (it may not exist yet for a moment after the lock).
    fn follow(files: &Files) -> Option<Self> {
        let started = Instant::now();
        loop {
            if let Some((file, _)) = Self::open_regular(&files.part) {
                return Some(Self::over(file, files, false));
            }
            if let Some(replay) = Self::replay(files) {
                return Some(replay);
            }
            if !files.lock.exists() || started.elapsed() > Duration::from_secs(2) {
                return None;
            }
            std::thread::sleep(POLL);
        }
    }

    fn over(file: File, files: &Files, finished: bool) -> Self {
        Self {
            file,
            files: files.clone(),
            finished,
            delivered: 0,
            last_bytes: Instant::now(),
            stall: STALL,
        }
    }

    fn read(&mut self, amt: usize) -> Followed {
        let mut buf = vec![0u8; amt.max(1)];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    buf.truncate(n);
                    self.delivered += n;
                    self.last_bytes = Instant::now();
                    return Followed::Bytes(buf);
                }
                Err(_) => return Followed::Lost,
            }
            if self.finished {
                return Followed::End;
            }
            if !self.files.lock.exists() {
                // The leader is done. Renamed, the file we hold is the finished render: drain what is left.
                if self.files.pcm.exists() {
                    self.finished = true;
                    continue;
                }
                return Followed::Lost;
            }
            if self.last_bytes.elapsed() > self.stall || !leader_alive(&self.files.lock) {
                return Followed::Lost;
            }
            std::thread::sleep(POLL);
        }
    }
}

#[cfg(test)]
#[path = "render_once_tests.rs"]
mod tests;
