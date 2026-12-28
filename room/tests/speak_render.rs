//! A TTS server that holds a mood bank and no voice of the configured name answers an unknown voice with an empty 200, and a Sonos
//! refuses the 44-byte WAV that makes. Against a fake TTS server on loopback that does the same: an empty render is `tts_render_empty`
//! and no clip reaches the player (the fake Sonos is never dialled), and a voices list holding only a mood bank makes
//! roomctl speak as that bank. Nothing here reaches a real speaker.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_vulpine-room");
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A TTS server: `banks` are listed as mood banks (kind `mood_bank`), `speaks` are the voices that render audio;
/// any other voice is answered with an empty 200, as the bank server answers an unknown voice.
struct FakeTts {
    port: u16,
    /// "GET /v1/audio/voices", "POST <voice>".
    seen: Arc<Mutex<Vec<String>>>,
}

fn read_request(conn: &mut TcpStream) -> Option<(String, String, String)> {
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut first = head.split("\r\n").next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let len = head
        .split("\r\n")
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    conn.read_exact(&mut body).ok()?;
    Some((method, path, String::from_utf8_lossy(&body).into_owned()))
}

/// A failed fixture call is told on stderr, so a hang-up in the fake servers is not invisible.
fn note<T, E: std::fmt::Display>(what: &str, result: Result<T, E>) {
    if let Err(error) = result {
        eprintln!("speak_render fixture: {what}: {error}");
    }
}

fn respond(conn: &mut TcpStream, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    note("write the fake head", conn.write_all(head.as_bytes()));
    note("write the fake body", conn.write_all(body));
}

impl FakeTts {
    fn start(banks: &[&str], speaks: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let listing = format!(
            r#"{{"voices": [{}]}}"#,
            banks
                .iter()
                .map(|b| format!(r#"{{"name": "{b}", "kind": "mood_bank", "default": "calm"}}"#))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let speaks: Vec<String> = speaks.iter().map(|v| (*v).to_string()).collect();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let Some((method, path, body)) = read_request(&mut conn) else {
                    continue;
                };
                if method == "GET" && path == "/v1/audio/voices" {
                    log.lock().unwrap().push("GET /v1/audio/voices".into());
                    respond(&mut conn, "application/json", listing.as_bytes());
                    continue;
                }
                let at = body.find(r#""voice": ""#).map_or(0, |i| i + 10);
                let voice = body[at..].split('"').next().unwrap_or("").to_string();
                // A request that carries a mood says so in the log.
                let mood = body
                    .find(r#""mood": ""#)
                    .and_then(|i| body[i + 9..].split('"').next())
                    .map(|mood| format!(" mood={mood}"))
                    .unwrap_or_default();
                log.lock().unwrap().push(format!("{method} {voice}{mood}"));
                let pcm = if speaks.contains(&voice) {
                    vec![1u8; 9600]
                } else {
                    Vec::new()
                };
                respond(&mut conn, "application/octet-stream", &pcm);
            }
        });
        Self { port, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// A Sonos player's port that only counts who dials it and hangs up (never answers a handshake).
fn counting_player() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dialled = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&dialled);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            drop(conn);
        }
    });
    (port, dialled)
}

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(tts_port: u16, target: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("roomctl-render-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("rooms.json"),
            format!(
                r#"{{"tts": {{"server": "http://127.0.0.1:{tts_port}", "voice": "operator"}}, "url_server": {{"bind": "127.0.0.1", "port": 0}}, "targets": {{"living-room": {target}}}}}"#
            ),
        )
        .unwrap();
        Self { dir }
    }

    fn speak(&self, extra: &[&str]) -> (i32, String) {
        let out = Command::new(BIN)
            .args([
                "speak",
                "--room",
                "living-room",
                "--text",
                "The laundry is done.",
                "--settle-s",
                "0",
            ])
            .args(extra)
            .env("HOME", &self.dir)
            .env("VULPINE_ROOMS_FILE", self.dir.join("rooms.json"))
            .env("ROOMCTL_COMPACT", "1")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    /// Every receipts.jsonl line roomctl wrote under the temp HOME.
    fn receipts(&self) -> String {
        let path = self
            .dir
            .join(".local/state/vulpine/room-speaker/receipts.jsonl");
        std::fs::read_to_string(path).unwrap_or_default()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        note("remove the test home", std::fs::remove_dir_all(&self.dir));
    }
}

fn sonos_target(player_port: u16) -> String {
    format!(
        r#"{{"driver": "sonos_clip", "host": "127.0.0.1", "port": {player_port}, "volume": 20, "stream": true}}"#
    )
}

#[test]
fn an_empty_render_is_tts_render_empty_and_never_reaches_the_player() {
    let tts = FakeTts::start(&[], &[]);
    let (player, dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let (code, stdout) = home.speak(&[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains(r#""ok": false"#), "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_render_empty""#),
        "{stdout}"
    );
    assert!(
        stdout.contains("the tts-server returned no audio for voice operator"),
        "{stdout}"
    );
    assert!(stdout.contains(r#""pcm_bytes": 0"#), "{stdout}");
    assert_eq!(
        dialled.load(Ordering::SeqCst),
        0,
        "no clip is handed to the player"
    );
    assert!(
        !stdout.contains("fetch_requests"),
        "the clip URL was never fetched: {stdout}"
    );
    assert_eq!(
        tts.seen(),
        ["POST operator", "GET /v1/audio/voices"],
        "one render, one look at the voices list, nothing to fall back to"
    );
    assert!(
        home.receipts().contains("tts_render_empty"),
        "the receipt is kept"
    );
    // the plain (not streamed) render says the same
    let (code, stdout) = home.speak(&["--no-stream", "--dry-run"]);
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_render_empty""#),
        "{stdout}"
    );
    assert_eq!(dialled.load(Ordering::SeqCst), 0);
}

#[test]
fn a_voices_list_holding_only_a_mood_bank_makes_roomctl_speak_as_that_bank() {
    let tts = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let (player, _dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let (code, stdout) = home.speak(&["--no-stream", "--dry-run"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(r#""voice": "vulpi-bank""#), "{stdout}");
    assert!(stdout.contains(r#""voice_asked": "operator""#), "{stdout}");
    assert!(stdout.contains(r#""pcm_bytes": 9600"#), "{stdout}");
    assert_eq!(
        tts.seen(),
        ["POST operator", "GET /v1/audio/voices", "POST vulpi-bank"]
    );
}

#[test]
fn the_streamed_path_opens_the_bank_before_the_player_is_told() {
    // The player's port answers no handshake, so the load fails after the render was opened as the bank.
    let tts = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let (player, dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let (_code, stdout) = home.speak(&[]);
    assert_eq!(
        tts.seen(),
        ["POST operator", "GET /v1/audio/voices", "POST vulpi-bank"],
        "{stdout}"
    );
    assert!(stdout.contains(r#""voice": "vulpi-bank""#), "{stdout}");
    assert!(stdout.contains(r#""voice_asked": "operator""#), "{stdout}");
    assert!(!stdout.contains("tts_render_empty"), "{stdout}");
    assert!(
        dialled.load(Ordering::SeqCst) > 0,
        "the player was told only after the render opened"
    );
}

#[test]
fn a_listed_voice_is_never_swapped_for_a_bank() {
    // `operator` is listed but renders nothing: the bank is not taken, the render is named empty.
    let tts = FakeTts::start(&["operator", "vulpi-bank"], &["vulpi-bank"]);
    let (player, dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let (code, stdout) = home.speak(&[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_render_empty""#),
        "{stdout}"
    );
    assert_eq!(tts.seen(), ["POST operator", "GET /v1/audio/voices"]);
    assert_eq!(dialled.load(Ordering::SeqCst), 0);
}

/// `--mood` rides every speech request a speak or a
/// render makes (the bank fallback, the streamed path) and the receipt says it; a word that is not a mood name is not
/// sent, and the receipt says it was ignored. Without `--mood` the requests are as before (the tests above).
#[test]
fn a_mood_rides_every_speech_request_of_a_speak_and_a_render() {
    let tts = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let (player, _dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let (code, stdout) = home.speak(&["--no-stream", "--dry-run", "--mood", "serious"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(r#""mood": "serious""#), "{stdout}");
    let asked = [
        "POST operator mood=serious",
        "GET /v1/audio/voices",
        "POST vulpi-bank mood=serious",
    ];
    assert_eq!(tts.seen(), asked);
    let streamed = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let home = Home::new(streamed.port, &sonos_target(player));
    let (_code, stdout) = home.speak(&["--mood", "serious"]);
    assert_eq!(streamed.seen(), asked, "{stdout}");
    let rendered = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let home = Home::new(
        rendered.port,
        r#"{"driver": "sonos_clip", "host": "127.0.0.1"}"#,
    );
    let out = home.dir.join("speech.pcm");
    let run = Command::new(BIN)
        .args([
            "render",
            "--text",
            "The garage is open.",
            "--mood",
            "serious",
            "--out",
        ])
        .arg(&out)
        .env("HOME", &home.dir)
        .env("VULPINE_ROOMS_FILE", home.dir.join("rooms.json"))
        .env("ROOMCTL_COMPACT", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    assert_eq!(run.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains(r#""mood": "serious""#), "{stdout}");
    assert_eq!(rendered.seen(), asked);
    let ignored = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let home = Home::new(ignored.port, &sonos_target(player));
    let (code, stdout) = home.speak(&["--no-stream", "--dry-run", "--mood", "Very Serious"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(r#""mood_ignored": true"#), "{stdout}");
    assert_eq!(
        ignored.seen(),
        ["POST operator", "GET /v1/audio/voices", "POST vulpi-bank"]
    );
}

/// `render --out` writes the same speech a speak gets (the mood-bank fallback included) to a new file,
/// and an empty render writes nothing.
#[test]
fn render_writes_the_speech_to_a_new_file_and_an_empty_render_writes_none() {
    let tts = FakeTts::start(&["vulpi-bank"], &["vulpi-bank"]);
    let home = Home::new(tts.port, r#"{"driver": "sonos_clip", "host": "127.0.0.1"}"#);
    let render = |out: &std::path::Path| {
        let run = Command::new(BIN)
            .args(["render", "--text", "The laundry is done.", "--out"])
            .arg(out)
            .env("HOME", &home.dir)
            .env("VULPINE_ROOMS_FILE", home.dir.join("rooms.json"))
            .env("ROOMCTL_COMPACT", "1")
            .output()
            .unwrap();
        (
            run.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&run.stdout).into_owned(),
        )
    };
    let out = home.dir.join("speech.pcm");
    let (code, stdout) = render(&out);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains(r#""ok": true"#), "{stdout}");
    assert!(stdout.contains(r#""voice": "vulpi-bank""#), "{stdout}");
    assert!(stdout.contains(r#""sample_rate_hz": 24000"#), "{stdout}");
    assert!(stdout.contains(r#""audible_ms_estimate": 200"#), "{stdout}");
    assert_eq!(std::fs::read(&out).unwrap().len(), 9600);
    assert!(
        home.receipts().is_empty(),
        "nothing played, nothing appended"
    );
    // the file is never overwritten
    let (code, stdout) = render(&out);
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains("out not written"), "{stdout}");

    let silent = FakeTts::start(&[], &[]);
    let quiet_home = Home::new(
        silent.port,
        r#"{"driver": "sonos_clip", "host": "127.0.0.1"}"#,
    );
    let quiet_out = quiet_home.dir.join("speech.pcm");
    let run = Command::new(BIN)
        .args(["render", "--text", "Hello.", "--out"])
        .arg(&quiet_out)
        .env("HOME", &quiet_home.dir)
        .env("VULPINE_ROOMS_FILE", quiet_home.dir.join("rooms.json"))
        .env("ROOMCTL_COMPACT", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert_eq!(run.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_render_empty""#),
        "{stdout}"
    );
    assert!(!quiet_out.exists(), "an empty render writes no file");
}

#[test]
fn refused_stream_and_render_verb_carry_tts_unreachable() {
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (player, dialled) = counting_player();
    let home = Home::new(closed_port, &sonos_target(player));
    let (code, stdout) = home.speak(&[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains(r#""ok": false"#), "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_unreachable""#),
        "{stdout}"
    );
    assert!(stdout.contains(r#""pcm_bytes": 0"#), "{stdout}");
    assert_eq!(dialled.load(Ordering::SeqCst), 0);
    assert!(home.receipts().contains("tts_unreachable"));

    let out = home.dir.join("down.pcm");
    let run = Command::new(BIN)
        .args(["render", "--text", "Hello.", "--out"])
        .arg(&out)
        .env("HOME", &home.dir)
        .env("VULPINE_ROOMS_FILE", home.dir.join("rooms.json"))
        .env("ROOMCTL_COMPACT", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert_eq!(run.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains(r#""reason": "tts_unreachable""#),
        "{stdout}"
    );
    assert!(!out.exists());
}

#[test]
fn bound_mood_bank_env_picks_house_bank_over_first_listed() {
    let tts = FakeTts::start(&["alt-bank", "house-bank"], &["alt-bank", "house-bank"]);
    let (player, _dialled) = counting_player();
    let home = Home::new(tts.port, &sonos_target(player));
    let run = Command::new(BIN)
        .args([
            "speak",
            "--room",
            "living-room",
            "--text",
            "Dinner is ready.",
            "--settle-s",
            "0",
            "--no-stream",
            "--dry-run",
        ])
        .env("HOME", &home.dir)
        .env("VULPINE_ROOMS_FILE", home.dir.join("rooms.json"))
        .env("VULPINE_TTS_MOOD_BANK", "house-bank")
        .env("ROOMCTL_COMPACT", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert_eq!(run.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains(r#""voice": "house-bank""#), "{stdout}");
    assert!(stdout.contains(r#""voice_asked": "operator""#), "{stdout}");
    assert_eq!(
        tts.seen(),
        ["POST operator", "GET /v1/audio/voices", "POST house-bank"]
    );

    let fallback_tts = FakeTts::start(&["alt-bank", "house-bank"], &["alt-bank", "house-bank"]);
    let fallback_home = Home::new(fallback_tts.port, &sonos_target(player));
    let out = fallback_home.dir.join("speech.pcm");
    let run = Command::new(BIN)
        .args(["render", "--text", "Dinner is ready.", "--out"])
        .arg(&out)
        .env("HOME", &fallback_home.dir)
        .env("VULPINE_ROOMS_FILE", fallback_home.dir.join("rooms.json"))
        .env("VULPINE_TTS_MOOD_BANK", "missing-bank")
        .env("ROOMCTL_COMPACT", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert_eq!(run.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains(r#""voice": "alt-bank""#), "{stdout}");
}
