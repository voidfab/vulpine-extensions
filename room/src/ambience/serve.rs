//! The serving process of one play: `roomctl ambience serve --id <id>`, started detached by `start`
//! in its own process group, so a gateway restart (launchd stopping the gateway's group) does not reach it. It
//! binds a listener on the rooms file's `url_server` address, points the player at one WAV stream of exactly the
//! play's length, and feeds it in real time plus a lead: the stream IS the timer. The last `fade_s` seconds fade to
//! silence inside the samples, the stream ends, and the player stops by itself; the process then stops the player
//! (only while it is still on this stream) and puts its volume back.
//!
//! A stop (`<id>.stop`) fades the player's volume to nothing over `STOP_FADE_S`, stops it and restores the
//! volume; the stream fades out on its own too, for a player whose volume cannot be ramped. If this process dies
//! the stream dies with it, so nothing can play on past a lost timer, and `status` reads the record as `lost`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::player::{Before, Player};
use super::sound::{wav_header, Envelope, Generator};
use super::store::{remove_quietly, wall_ms, Book, Play, State};
use vulpine_helper_support::best_effort;

/// A stop fades the player's volume out over this long.
pub const STOP_FADE_S: u64 = 3;
/// The player must fetch the stream within this long of being told, or the play fails.
pub const FETCH_DEADLINE_MS: u64 = 15_000;
/// No connection for this long before the end: the player stopped fetching (interrupted).
pub const INTERRUPT_AFTER_MS: u64 = 90_000;
/// How far ahead of real time the stream is fed (a player buffers that much), seconds.
pub const DEFAULT_LEAD_S: u64 = 6;
/// Minimum wall-clock lag behind stream position treated as a player pause (ms).
pub const PAUSE_THRESHOLD_MS: u64 = 1_000;
const HEARTBEAT_EVERY_MS: u64 = 2_000;
const END_GRACE_MS: u64 = 2_000;
const TICK: Duration = Duration::from_millis(200);
const MAX_OPEN_CONNS: usize = 32;
const MAX_HEAD_BYTES: usize = 8_192;

/// What the stream threads and the timer loop share.
struct Stream {
    path: String,
    sound: String,
    rate: u32,
    env: Envelope,
    lead: u64,
    /// The stop fade (start sample, length) once a stop is asked.
    stop: Mutex<Option<(u64, u64)>>,
    /// The end of the last chunk written (the play head plus the lead).
    cursor: AtomicU64,
    /// The first fetch, wall-clock ms (0: none yet).
    first_fetch_ms: AtomicU64,
    /// Accumulated wall-clock pause duration in samples (monotonic max).
    paused_samples: AtomicU64,
    open: AtomicUsize,
    last_close: Mutex<Option<Instant>>,
    connections: AtomicU64,
    shutdown: AtomicBool,
}

impl Stream {
    fn stop_now(&self) -> Option<(u64, u64)> {
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_pause(&self, now_ms: u64, played_override: Option<u64>) {
        let first = self.first_fetch_ms.load(Ordering::Relaxed);
        if first == 0 {
            return;
        }
        let rate = u64::from(self.rate).max(1);
        let expected = now_ms.saturating_sub(first).saturating_mul(rate) / 1_000;
        let played = played_override.unwrap_or_else(|| {
            self.cursor
                .load(Ordering::Relaxed)
                .saturating_sub(self.lead)
        });
        let lag = expected.saturating_sub(played);
        let threshold = PAUSE_THRESHOLD_MS.saturating_mul(rate) / 1_000;
        if lag >= threshold {
            self.paused_samples.fetch_max(lag, Ordering::Relaxed);
        }
    }

    fn effective_env(&self) -> Envelope {
        let paused = self.paused_samples.load(Ordering::Relaxed);
        if paused == 0 {
            return self.env;
        }
        let cursor = self.cursor.load(Ordering::Relaxed);
        self.env.shorten_for_pause(cursor, paused)
    }

    fn end(&self) -> u64 {
        self.effective_env().end(self.stop_now())
    }

    /// The samples still to be heard: what is left to send plus the lead the player holds.
    fn remaining_samples(&self) -> u64 {
        let played = self
            .cursor
            .load(Ordering::Relaxed)
            .saturating_sub(self.lead);
        self.end().saturating_sub(played)
    }
}

/// Run the play `id` to its end. The exit code is 0 unless the record cannot be read.
pub fn serve(book: &Book, id: &str, bind: &str, advertise: &str, port: u16, token: &str) -> i32 {
    let Some(mut play) = book.read(id) else {
        eprintln!("roomctl ambience serve: no record {id}");
        return 2;
    };
    let fail = |play: &mut Play, error: String| {
        play.error = Some(error);
        play.settle(State::Failed, wall_ms());
        write(book, play);
        0
    };
    let listener = match TcpListener::bind((bind, port)) {
        Ok(l) => l,
        Err(e) => return fail(&mut play, format!("could not listen on {bind}:{port}: {e}")),
    };
    let port = listener.local_addr().map_or(port, |a| a.port());
    let rate = play.rate;
    let total = play.duration_ms.saturating_mul(u64::from(rate)) / 1_000;
    let lead_s = play
        .target
        .get("ambience_lead_s")
        .and_then(|v| match v {
            crate::pyjson::Value::Int(d) => d.parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(DEFAULT_LEAD_S)
        .min(60);
    let stream = Arc::new(Stream {
        path: format!("/ambience/{token}.wav"),
        sound: play.sound.clone(),
        rate,
        env: Envelope::new(total, rate, play.fade_s),
        lead: lead_s.saturating_mul(u64::from(rate)),
        stop: Mutex::new(None),
        cursor: AtomicU64::new(0),
        first_fetch_ms: AtomicU64::new(0),
        paused_samples: AtomicU64::new(0),
        open: AtomicUsize::new(0),
        last_close: Mutex::new(None),
        connections: AtomicU64::new(0),
        shutdown: AtomicBool::new(false),
    });
    let url = format!("http://{advertise}:{port}{}", stream.path);
    let accept = {
        let stream = Arc::clone(&stream);
        std::thread::spawn(move || accept_loop(&listener, &stream))
    };
    play.pid = Some(std::process::id());
    play.heartbeat_ms = Some(wall_ms());
    write(book, &play);
    let title = super::sound::lookup(&play.sound).map_or("vulpine ambience", |s| s.label);
    let mut player = match Player::from_target(&play.target) {
        Ok(p) => p,
        Err(e) => return finish_early(book, &mut play, &stream, accept, describe(&e)),
    };
    let told = Instant::now();
    let before = match player.begin(&url, play.volume, title) {
        Ok(b) => b,
        Err(e) => return finish_early(book, &mut play, &stream, accept, describe(&e)),
    };
    let mut last_beat = Instant::now();
    let mut complete_at: Option<Instant> = None;
    loop {
        std::thread::sleep(TICK);
        let now = wall_ms();
        let fetched = stream.first_fetch_ms.load(Ordering::Relaxed);
        if play.state == State::Starting && fetched > 0 {
            play.state = State::Playing;
            play.started_at_ms = Some(fetched);
            beat(&mut play, &stream, now);
            write(book, &play);
        }
        if book.stop_asked(id) {
            stream.record_pause(now, None);
            play.state = State::Stopping;
            play.stop_reason = Some(stop_reason(book, id));
            let ramp_ms = {
                let at = stream.cursor.load(Ordering::Relaxed);
                let paused = stream.paused_samples.load(Ordering::Relaxed);
                let default_len = STOP_FADE_S.saturating_mul(u64::from(rate));
                let len = stream.env.stop_fade_len(at, paused, default_len);
                *stream
                    .stop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((at, len));
                (len.saturating_mul(1_000) / u64::from(rate).max(1)).min(STOP_FADE_S * 1_000)
            };
            beat(&mut play, &stream, now);
            write(book, &play);
            let handed_over = wind_down(&mut player, &url, &before, Some((play.volume, ramp_ms)));
            play.handed_over = handed_over;
            play.settle(State::Stopped, wall_ms());
            break;
        }
        if play.state == State::Starting
            && told.elapsed() > Duration::from_millis(FETCH_DEADLINE_MS)
        {
            play.error = Some("the player did not fetch the stream".to_string());
            play.handed_over = wind_down(&mut player, &url, &before, None);
            play.settle(State::Failed, wall_ms());
            break;
        }
        if play.state == State::Playing {
            stream.record_pause(now, None);
            let end = stream.end();
            if complete_at.is_none() && stream.cursor.load(Ordering::Relaxed) >= end {
                complete_at = Some(Instant::now());
            }
            let lead_ms = lead_s.saturating_mul(1_000).saturating_add(END_GRACE_MS);
            if complete_at.is_some_and(|t| t.elapsed() > Duration::from_millis(lead_ms)) {
                play.handed_over = wind_down(&mut player, &url, &before, None);
                play.ends_at_ms = Some(wall_ms());
                play.settle(State::Finished, wall_ms());
                break;
            }
            if complete_at.is_none() && interrupted(&stream) {
                play.error = Some("the player stopped fetching the stream".to_string());
                play.handed_over = restore_only(&mut player, &url, &before);
                play.settle(State::Interrupted, wall_ms());
                break;
            }
        }
        if last_beat.elapsed() > Duration::from_millis(HEARTBEAT_EVERY_MS) {
            last_beat = Instant::now();
            beat(&mut play, &stream, now);
            write(book, &play);
        }
    }
    write(book, &play);
    stream.shutdown.store(true, Ordering::Relaxed);
    if accept.join().is_err() {
        eprintln!("roomctl ambience serve: the listener thread panicked");
    }
    if let Some(path) = book.stop_path(id) {
        remove_quietly(&path);
    }
    0
}

fn write(book: &Book, play: &Play) {
    if let Err(e) = book.write(play) {
        eprintln!("roomctl ambience: could not write {}: {e}", play.id);
    }
}

fn describe(e: &crate::Fail) -> String {
    match e {
        crate::Fail::Py(p) => p.named(),
        crate::Fail::Exit(text) => text.clone(),
    }
}

fn finish_early(
    book: &Book,
    play: &mut Play,
    stream: &Stream,
    accept: std::thread::JoinHandle<()>,
    error: String,
) -> i32 {
    play.error = Some(error);
    play.settle(State::Failed, wall_ms());
    write(book, play);
    stream.shutdown.store(true, Ordering::Relaxed);
    if accept.join().is_err() {
        eprintln!("roomctl ambience serve: the listener thread panicked");
    }
    0
}

/// The stop file's word: `replaced` when `start` put another sound in the room, else `asked`.
fn stop_reason(book: &Book, id: &str) -> String {
    let text = book
        .stop_path(id)
        .and_then(|p| super::store::read_regular_bounded(&p, 1024).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    if text.trim() == "replaced" {
        "replaced".to_string()
    } else {
        "asked".to_string()
    }
}

/// The heartbeat: alive now, and when the sound will have faded away.
fn beat(play: &mut Play, stream: &Stream, now: u64) {
    play.heartbeat_ms = Some(now);
    if play.state != State::Starting {
        let rate = u64::from(stream.rate).max(1);
        let left_ms = stream.remaining_samples().saturating_mul(1_000) / rate;
        play.ends_at_ms = Some(now.saturating_add(left_ms));
    }
}

fn interrupted(stream: &Stream) -> bool {
    if stream.open.load(Ordering::Relaxed) > 0 {
        return false;
    }
    stream
        .last_close
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some_and(|t| t.elapsed() > Duration::from_millis(INTERRUPT_AFTER_MS))
}

/// End the play on the player: with `ramp_from`, fade its volume down first; then stop it and restore its volume,
/// but only while it is still on this stream. True when it was on something else (handed over, left alone).
fn wind_down(
    player: &mut Player,
    url: &str,
    before: &Before,
    ramp_from: Option<(i64, u64)>,
) -> bool {
    if player.ours(url).ok().flatten() == Some(false) {
        return true;
    }
    if let Some((from, ramp_ms)) = ramp_from {
        if ramp_ms > 0 {
            let steps: i64 = 6;
            let pause = Duration::from_millis((ramp_ms / 6).max(1));
            for k in 1..=steps {
                if let Err(e) = player.set_volume(from * (steps - k) / steps) {
                    eprintln!("roomctl ambience: volume ramp: {}", describe(&e));
                    break;
                }
                std::thread::sleep(pause);
            }
        }
    }
    if let Err(e) = player.stop() {
        eprintln!("roomctl ambience: stop: {}", describe(&e));
    }
    if let Err(e) = player.restore(before) {
        eprintln!("roomctl ambience: volume restore: {}", describe(&e));
    }
    false
}

/// Put the volume back without stopping anything (the player already left the stream).
fn restore_only(player: &mut Player, url: &str, before: &Before) -> bool {
    if player.ours(url).ok().flatten() == Some(false) {
        return true;
    }
    if let Err(e) = player.restore(before) {
        eprintln!("roomctl ambience: volume restore: {}", describe(&e));
    }
    false
}

fn accept_loop(listener: &TcpListener, stream: &Arc<Stream>) {
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("roomctl ambience: listener: {e}");
        return;
    }
    while !stream.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut conn, _)) => {
                if conn.set_nonblocking(false).is_err() {
                    continue;
                }
                if stream.open.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN_CONNS {
                    stream.open.fetch_sub(1, Ordering::SeqCst);
                    best_effort::said(conn.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    ));
                    continue;
                }
                let stream = Arc::clone(stream);
                struct OpenGuard(Arc<Stream>);
                impl Drop for OpenGuard {
                    fn drop(&mut self) {
                        self.0.open.fetch_sub(1, Ordering::SeqCst);
                        *self
                            .0
                            .last_close
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(Instant::now());
                    }
                }
                std::thread::spawn(move || {
                    let guard = OpenGuard(stream);
                    if let Err(e) = handle(conn, &guard.0) {
                        eprintln!("roomctl ambience: connection: {e}");
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("roomctl ambience: accept: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// A request's method, path and the start of its `Range: bytes=N-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub range_start: Option<u64>,
}

pub fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    if method.is_empty()
        || crate::byte_range::has_ws_or_ctrl(&method)
        || path.is_empty()
        || crate::byte_range::has_ws_or_ctrl(&path)
    {
        return None;
    }
    let mut range_start = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("range") {
            range_start = value
                .trim()
                .strip_prefix("bytes=")
                .and_then(|r| r.split('-').next())
                .and_then(|n| n.trim().parse().ok());
        }
    }
    Some(Request {
        method,
        path,
        range_start,
    })
}

fn read_head(conn: &mut TcpStream) -> std::io::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "request header timed out",
            ));
        }
        conn.set_read_timeout(Some(left))?;
        if head.len() >= MAX_HEAD_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request header too large",
            ));
        }
        if conn.read(&mut byte)? == 0 {
            break;
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn handle(mut conn: TcpStream, stream: &Stream) -> std::io::Result<()> {
    let head = match read_head(&mut conn) {
        Ok(h) => h,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return conn.write_all(
                b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        Err(e) => return Err(e),
    };
    let Some(req) = parse_request(&head) else {
        return Ok(());
    };
    if req.path != stream.path || !matches!(req.method.as_str(), "GET" | "HEAD") {
        return conn.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
    let total_bytes = 44u64.saturating_add(stream.env.total.saturating_mul(2));
    if req.range_start.is_some_and(|off| off >= total_bytes) {
        return conn.write_all(
            format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total_bytes}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        );
    }
    let offset = req.range_start.unwrap_or(0);
    let status = if req.range_start.is_some() {
        format!(
            "206 Partial Content\r\nContent-Range: bytes {offset}-{}/{total_bytes}",
            total_bytes.saturating_sub(1)
        )
    } else {
        "200 OK".to_string()
    };
    conn.write_all(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            total_bytes.saturating_sub(offset)
        )
        .as_bytes(),
    )?;
    if req.method == "HEAD" {
        return Ok(());
    }
    let n = stream.connections.fetch_add(1, Ordering::Relaxed);
    if stream.first_fetch_ms.load(Ordering::Relaxed) == 0 {
        stream.first_fetch_ms.store(wall_ms(), Ordering::Relaxed);
    }
    if offset < 44 {
        let header = wav_header(stream.env.total, stream.rate);
        conn.write_all(&header[usize::try_from(offset).unwrap_or(44)..])?;
    }
    let byte_in_data = offset.saturating_sub(44);
    let mut i = byte_in_data / 2;
    let mut skip_first_byte = byte_in_data % 2 == 1;
    if n > 0 || i > 0 {
        stream.record_pause(wall_ms(), Some(i));
    }
    let mut gen = Generator::new(&stream.sound, stream.rate, n.wrapping_add(i));
    let rate = u64::from(stream.rate).max(1);
    let chunk = (rate / 10).clamp(1, 48_000);
    let opened = Instant::now();
    let start = i;
    let mut pcm = vec![0i16; usize::try_from(chunk).unwrap_or(4_800)];
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    loop {
        let stop = stream.stop_now();
        let env = stream.effective_env();
        let end = i.saturating_add(chunk).min(env.end(stop));
        if i >= end || stream.shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        // real time from where this connection started, plus the lead
        loop {
            let elapsed_ms = u64::try_from(opened.elapsed().as_millis()).unwrap_or(u64::MAX);
            let allowed = start
                .saturating_add(stream.lead)
                .saturating_add(elapsed_ms.saturating_mul(rate) / 1_000);
            if end <= allowed || stream.shutdown.load(Ordering::Relaxed) {
                break;
            }
            let wait_ms = (end - allowed).saturating_mul(1_000) / rate;
            std::thread::sleep(Duration::from_millis(wait_ms.clamp(5, 100)));
        }
        let len = usize::try_from(end - i).unwrap_or(0);
        gen.fill(i, &mut pcm[..len], &env, stop);
        bytes.clear();
        for sample in &pcm[..len] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let from = usize::from(skip_first_byte);
        skip_first_byte = false;
        conn.write_all(&bytes[from..])?;
        stream.cursor.store(end, Ordering::Relaxed);
        i = end;
    }
}

#[cfg(test)]
mod serve_tests {
    use super::*;

    #[test]
    fn parse_request_rejects_control_characters() {
        assert!(parse_request("GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").is_some());
        assert!(parse_request("GET /bad\x00path HTTP/1.1\r\n\r\n").is_none());
        assert!(parse_request("G\tET /ok HTTP/1.1\r\n\r\n").is_none());
    }
}
