//! A room line plays from its first rendered block, and a voice that stalls mid-line ends it.
//!
//! A fake TTS server paces its PCM like a voice rendering faster than real time; a fake satellite bridge fetches
//! the announced URL the way a Voice PE does and stamps when its first PCM byte arrives. The bench at the bottom
//! (`--ignored bench_first_audio`) prints the before/after numbers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vulpine_helper_support::best_effort;

const BIN: &str = env!("CARGO_BIN_EXE_vulpine-room");
static SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // Short: a unix socket path is capped at 104 bytes on macOS.
        let dir = std::env::temp_dir().join(format!("vss-{}-{n}", std::process::id()));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir }
    }

    fn rooms(&self, json: &str) -> PathBuf {
        let p = self.dir.join(format!(
            "rooms-{}.json",
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&p, json).unwrap();
        p
    }

    fn run(&self, rooms: &Path, args: &[&str]) -> (i32, String) {
        let out = Command::new(BIN)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.dir)
            .env("VULPINE_ROOMS_FILE", rooms)
            .env("ROOMCTL_COMPACT", "1")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        best_effort::remove_dir_all(&self.dir);
    }
}

/// How the fake voice renders: `first_ms` to its first block, then a block every `gap_ms`; `hang_ms` of silence
/// after the first block (a hung worker) before the rest.
#[derive(Clone, Copy)]
struct Voice {
    first_ms: u64,
    gap_ms: u64,
    blocks: usize,
    hang_ms: u64,
    /// Silence before the response head (a server that has not started the line at all).
    head_ms: u64,
}

/// 4800 bytes: 100 ms of 24 kHz mono PCM16.
const BLOCK: usize = 4800;

/// A paced fake TTS server. Returns its port and when it wrote its last block (per request, in order).
fn fake_tts(voice: Voice) -> (u16, Arc<Mutex<Vec<Instant>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let ends = Arc::new(Mutex::new(Vec::new()));
    let ends2 = Arc::clone(&ends);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let ends = Arc::clone(&ends2);
            std::thread::spawn(move || serve_voice(conn, voice, &ends));
        }
    });
    (port, ends)
}

fn serve_voice(mut conn: TcpStream, voice: Voice, ends: &Mutex<Vec<Instant>>) {
    best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(2))));
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
        if conn.read(&mut b).unwrap_or(0) == 0 {
            return;
        }
        head.push(b[0]);
    }
    let lower = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let clen = lower
        .split("content-length:")
        .nth(1)
        .and_then(|v| v.split("\r\n").next())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; clen.min(65_536)];
    best_effort::note("read the stream", conn.read_exact(&mut body));
    std::thread::sleep(Duration::from_millis(voice.head_ms));
    best_effort::said(conn.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    ));
    std::thread::sleep(Duration::from_millis(voice.first_ms));
    for i in 0..voice.blocks {
        if i == 1 && voice.hang_ms > 0 {
            std::thread::sleep(Duration::from_millis(voice.hang_ms));
        } else if i > 0 {
            std::thread::sleep(Duration::from_millis(voice.gap_ms));
        }
        let mut chunk = format!("{BLOCK:x}\r\n").into_bytes();
        chunk.extend(std::iter::repeat_n(0x22u8, BLOCK));
        chunk.extend_from_slice(b"\r\n");
        if conn.write_all(&chunk).is_err() {
            return;
        }
    }
    best_effort::said(conn.write_all(b"0\r\n\r\n"));
    ends.lock().unwrap().push(Instant::now());
}

/// What the fake device saw of one fetched clip.
#[derive(Debug, Default, Clone)]
struct Fetch {
    chunked: bool,
    content_length: Option<usize>,
    wav_data_len: Option<u32>,
    first_pcm: Option<Instant>,
    body_bytes: usize,
}

/// GETs `url` as a player does and stamps its first PCM byte (past the 44-byte WAV header).
fn device_fetch(url: &str) -> Fetch {
    let rest = url.strip_prefix("http://").unwrap();
    let (hostport, path) = rest.split_once('/').unwrap();
    let mut conn = TcpStream::connect(hostport).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    conn.write_all(format!("GET /{path} HTTP/1.1\r\nHost: {hostport}\r\n\r\n").as_bytes())
        .unwrap();
    let mut r = BufReader::new(conn);
    let mut fetch = Fetch::default();
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        let l = line.to_ascii_lowercase();
        if l.starts_with("transfer-encoding:") && l.contains("chunked") {
            fetch.chunked = true;
        }
        if let Some(v) = l.strip_prefix("content-length:") {
            fetch.content_length = v.trim().parse().ok();
        }
    }
    let mut body: Vec<u8> = Vec::new();
    let mut take = |bytes: &[u8], fetch: &mut Fetch| {
        body.extend_from_slice(bytes);
        fetch.body_bytes = body.len();
        if fetch.first_pcm.is_none() && body.len() > 44 {
            fetch.first_pcm = Some(Instant::now());
        }
        if fetch.wav_data_len.is_none() && body.len() >= 44 {
            fetch.wav_data_len = Some(u32::from_le_bytes(body[40..44].try_into().unwrap()));
        }
    };
    if fetch.chunked {
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let n = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            let mut chunk = vec![0u8; n];
            if r.read_exact(&mut chunk).is_err() {
                break;
            }
            take(&chunk, &mut fetch);
            let mut crlf = [0u8; 2];
            best_effort::note("read the stream", r.read_exact(&mut crlf));
        }
    } else {
        let mut buf = [0u8; 4096];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            take(&buf[..n], &mut fetch);
            // A player stops at the stated length; the clip server keeps the connection open after it.
            if fetch
                .content_length
                .is_some_and(|len| fetch.body_bytes >= len)
            {
                break;
            }
        }
    }
    fetch
}

fn json_str(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\": \"");
    let at = line.find(&pat)? + pat.len();
    let end = line[at..].find('"')?;
    Some(line[at..at + end].to_string())
}

/// A fake satellite bridge on a unix socket: an announce fetches the URL to its end, then acks.
fn fake_satellite(sock: PathBuf) -> Arc<Mutex<Vec<(String, Fetch)>>> {
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut line = Vec::new();
            let mut b = [0u8; 1];
            while conn.read(&mut b).unwrap_or(0) == 1 && b[0] != b'\n' {
                line.push(b[0]);
            }
            let req = String::from_utf8_lossy(&line).into_owned();
            let fetch = json_str(&req, "url")
                .map(|u| device_fetch(&u))
                .unwrap_or_default();
            seen2.lock().unwrap().push((req, fetch));
            best_effort::said(
                conn.write_all(b"{\"ok\":true,\"ack_ms\":900,\"state\":\"audio_completed\"}\n"),
            );
        }
    });
    seen
}

fn satellite_rooms(s: &Scratch, tts_port: u16, sock: &Path, extra: &str) -> PathBuf {
    s.rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:{tts_port}","voice":"operator"{extra}}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"puck":{{"driver":"satellite","control_socket":"{}","volume":30}}}}}}"#,
        sock.display()
    ))
}

const LINE: &str = "Dinner is ready, come to the kitchen.";

/// One speak on the fake satellite: (exit, receipt, first PCM at the device, the voice's last block), both times
/// from the speak's start.
fn speak_once(voice: Voice, extra_args: &[&str]) -> (i32, String, Fetch, Duration, Duration) {
    let s = Scratch::new();
    let (tts_port, ends) = fake_tts(voice);
    let sock = s.dir.join("p.sock");
    let seen = fake_satellite(sock.clone());
    let rooms = satellite_rooms(&s, tts_port, &sock, "");
    let mut args = vec!["speak", "--room", "puck", "--text", LINE, "--settle-s", "0"];
    args.extend_from_slice(extra_args);
    let t0 = Instant::now();
    let (code, stdout) = s.run(&rooms, &args);
    let fetch = seen
        .lock()
        .unwrap()
        .first()
        .map(|(_, f)| f.clone())
        .unwrap_or_default();
    let first = fetch.first_pcm.map_or(Duration::MAX, |t| t - t0);
    let end = ends
        .lock()
        .unwrap()
        .first()
        .map_or(Duration::MAX, |t| *t - t0);
    (code, stdout, fetch, first, end)
}

const PACED: Voice = Voice {
    first_ms: 150,
    gap_ms: 60,
    blocks: 12,
    hang_ms: 0,
    head_ms: 0,
};

#[test]
fn satellite_line_plays_from_its_first_block() {
    let (code, stdout, fetch, first, end) = speak_once(PACED, &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"stream\": true"), "{stdout}");
    assert!(
        first < end,
        "first audio {first:?} came after the voice's last block {end:?}: {stdout}"
    );
    // the shape a Voice PE plays from the bridge's own streams: chunked, open-ended WAV header
    assert!(fetch.chunked, "{fetch:?}");
    assert_eq!(fetch.content_length, None, "{fetch:?}");
    assert_eq!(fetch.wav_data_len, Some(u32::MAX), "{fetch:?}");
    assert_eq!(fetch.body_bytes, 44 + 12 * BLOCK * 2, "{fetch:?}");
    assert!(stdout.contains("\"stream_lead_ms\": 300"), "{stdout}");
    assert!(stdout.contains("\"stream_first_sent_ms\""), "{stdout}");
}

#[test]
fn satellite_no_stream_still_renders_whole() {
    let (code, stdout, fetch, first, end) = speak_once(PACED, &["--no-stream"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(!stdout.contains("\"stream\": true"), "{stdout}");
    assert!(first > end, "{stdout}");
    assert!(!fetch.chunked, "{fetch:?}");
    assert_eq!(fetch.content_length, Some(44 + 12 * BLOCK * 2), "{fetch:?}");
}

const HUNG: Voice = Voice {
    first_ms: 50,
    gap_ms: 10,
    blocks: 3,
    hang_ms: 4_000,
    head_ms: 0,
};

#[test]
fn a_voice_that_stalls_mid_line_ends_the_line_named() {
    for (args, want_code) in [(&["--no-stream"][..], 3), (&[][..], 1)] {
        let s = Scratch::new();
        let (tts_port, _) = fake_tts(HUNG);
        let sock = s.dir.join("p.sock");
        let _seen = fake_satellite(sock.clone());
        let rooms = satellite_rooms(&s, tts_port, &sock, r#","line_stall_ms":300"#);
        let mut a = vec!["speak", "--room", "puck", "--text", LINE, "--settle-s", "0"];
        a.extend_from_slice(args);
        let t0 = Instant::now();
        let (code, stdout) = s.run(&rooms, &a);
        let took = t0.elapsed();
        assert_eq!(code, want_code, "{args:?}: {stdout}");
        assert!(
            stdout.contains("\"reason\": \"tts_line_stalled\""),
            "{args:?}: {stdout}"
        );
        assert!(
            took < Duration::from_millis(3_000),
            "{args:?} took {took:?}: {stdout}"
        );
    }
}

#[test]
fn line_stall_zero_turns_the_bound_off() {
    let s = Scratch::new();
    let voice = Voice {
        hang_ms: 700,
        ..HUNG
    };
    let (tts_port, _) = fake_tts(voice);
    let sock = s.dir.join("p.sock");
    let _seen = fake_satellite(sock.clone());
    let rooms = satellite_rooms(&s, tts_port, &sock, r#","line_stall_ms":0"#);
    let (code, stdout) = s.run(
        &rooms,
        &[
            "speak",
            "--room",
            "puck",
            "--text",
            LINE,
            "--settle-s",
            "0",
            "--no-stream",
        ],
    );
    assert_eq!(code, 0, "{stdout}");
}

#[test]
fn offline_satellite_with_a_fallback_gets_the_line_whole() {
    let s = Scratch::new();
    let (tts_port, _) = fake_tts(PACED);
    let cli = s.dir.join("fb.sh");
    std::fs::write(
        &cli,
        "#!/bin/sh\nprintf '{\"ack_ms\": 77, \"bytes\": %s}\\n' \"$(wc -c < \"$1\" | tr -d ' ')\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let rooms = s.rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:{tts_port}","voice":"operator"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"puck":{{"driver":"satellite","control_socket":"{}","fallback_room":"fb"}},"fb":{{"driver":"cli","command":["{}","{{wav}}"]}}}}}}"#,
        s.dir.join("absent.sock").display(),
        cli.display()
    ));
    let (code, stdout) = s.run(
        &rooms,
        &["speak", "--room", "puck", "--text", LINE, "--settle-s", "0"],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"fallback_used\": true"), "{stdout}");
    assert!(
        stdout.contains("\"stream_fallback\": \"satellite_offline\""),
        "{stdout}"
    );
    // the fallback's {wav} holds the whole line: 12 blocks, upsampled to 48 kHz, behind its header
    assert!(
        stdout.contains(&format!("\"bytes\": {}", 44 + 12 * BLOCK * 2)),
        "{stdout}"
    );
}

// ---------------------------------------------------------------- upnp streams, the first-byte bound

/// What the fake UPnP renderer saw: its volume writes and the clip fetch, stamped.
#[derive(Default)]
struct Renderer {
    state: String,
    /// `false`: a renderer that takes the URL and never fetches it (a wedged network player).
    fetches: bool,
    url: Option<String>,
    volume_sets: Vec<(Instant, i64)>,
    fetch: Option<Fetch>,
    fetch_start: Option<Instant>,
    fetch_end: Option<Instant>,
}

/// A fake UPnP media renderer: AVTransport and RenderingControl SOAP on two paths, volume 30. `Play` fetches the
/// clip URL at once (the way the fixtures' renderer does) and reads PLAYING until the fetch ends, then STOPPED.
fn fake_upnp(fetches: bool) -> (u16, Arc<Mutex<Renderer>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(Renderer {
        state: "STOPPED".into(),
        fetches,
        ..Renderer::default()
    }));
    let shared = Arc::clone(&state);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || serve_soap(conn, &shared));
        }
    });
    (port, state)
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let at = text.find(open)? + open.len();
    let end = text[at..].find(close)?;
    Some(&text[at..at + end])
}

fn serve_soap(mut conn: TcpStream, shared: &Arc<Mutex<Renderer>>) {
    best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(5))));
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
        if conn.read(&mut b).unwrap_or(0) == 0 {
            return;
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let lower = head.to_ascii_lowercase();
    let clen = lower
        .split("content-length:")
        .nth(1)
        .and_then(|v| v.split("\r\n").next())
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; clen];
    best_effort::note("read the stream", conn.read_exact(&mut body));
    let body = String::from_utf8_lossy(&body).into_owned();
    let action = between(&head, "#", "\"").unwrap_or("").to_string();
    let reply = {
        let mut r = shared.lock().unwrap();
        match action.as_str() {
            "GetTransportInfo" => {
                format!("<CurrentTransportState>{}</CurrentTransportState>", r.state)
            }
            "GetVolume" => "<CurrentVolume>30</CurrentVolume>".to_string(),
            "SetVolume" => {
                let v = between(&body, "<DesiredVolume>", "<").and_then(|v| v.parse().ok());
                r.volume_sets.push((Instant::now(), v.unwrap_or(-1)));
                String::new()
            }
            "SetAVTransportURI" => {
                r.url = between(&body, "<CurrentURI>", "<").map(|u| u.replace("&amp;", "&"));
                String::new()
            }
            "Stop" => {
                r.state = "STOPPED".into();
                String::new()
            }
            "Play" => {
                r.state = "PLAYING".into();
                if let Some(url) = r.url.clone().filter(|_| r.fetches) {
                    r.fetch_start = Some(Instant::now());
                    let shared = Arc::clone(shared);
                    std::thread::spawn(move || {
                        let fetch = device_fetch(&url);
                        let mut r = shared.lock().unwrap();
                        r.fetch_end = Some(Instant::now());
                        r.fetch = Some(fetch);
                        r.state = "STOPPED".into();
                    });
                }
                String::new()
            }
            _ => String::new(),
        }
    };
    let xml = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>{reply}</s:Body></s:Envelope>"
    );
    best_effort::said(conn.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
            xml.len()
        )
        .as_bytes(),
    ));
}

fn upnp_rooms(s: &Scratch, tts_port: u16, upnp_port: u16, extra_tts: &str, row: &str) -> PathBuf {
    s.rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:{tts_port}","voice":"operator"{extra_tts}}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"office":{{"driver":"upnp","host":"127.0.0.1","port":{upnp_port},"avtransport_control":"/ctl/avt","rendering_control":"/ctl/rc","volume":25{row}}}}}}}"#
    ))
}

/// A line that renders for about 4.8 s: longer than the provisional length (chars * 90 ms, at least 2 s) the
/// streamed play used to wait.
const LONG_RENDER: Voice = Voice {
    first_ms: 100,
    gap_ms: 60,
    blocks: 80,
    hang_ms: 0,
    head_ms: 0,
};

fn speak_upnp(
    voice: Voice,
    row: &str,
    extra_tts: &str,
    extra: &[&str],
) -> (i32, String, Renderer, Instant) {
    let s = Scratch::new();
    let (tts_port, _) = fake_tts(voice);
    let (upnp_port, state) = fake_upnp(true);
    let rooms = upnp_rooms(&s, tts_port, upnp_port, extra_tts, row);
    let mut args = vec![
        "speak",
        "--room",
        "office",
        "--text",
        LINE,
        "--settle-s",
        "0",
    ];
    args.extend_from_slice(extra);
    let t0 = Instant::now();
    let (code, stdout) = s.run(&rooms, &args);
    // the renderer's fetch thread stores its result a moment after the stream ends
    for _ in 0..40 {
        if state.lock().unwrap().fetch.is_some() || !state.lock().unwrap().fetches {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut r = state.lock().unwrap();
    let seen = Renderer {
        state: r.state.clone(),
        fetches: r.fetches,
        url: r.url.take(),
        volume_sets: r.volume_sets.clone(),
        fetch: r.fetch.take(),
        fetch_start: r.fetch_start,
        fetch_end: r.fetch_end,
    };
    (code, stdout, seen, t0)
}

#[test]
fn upnp_row_that_streams_acks_and_restores_the_volume_at_the_streams_end() {
    let (code, stdout, r, _) = speak_upnp(LONG_RENDER, r#","stream":true"#, "", &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"stream\": true"), "{stdout}");
    let fetch = r.fetch.as_ref().expect("the renderer fetched the clip");
    assert_eq!(fetch.body_bytes, 44 + 80 * BLOCK * 2, "{fetch:?}");
    // the ack is the renderer's own PLAYING -> STOPPED, taken at the end of the stream
    assert!(stdout.contains("\"source\": \"measured\""), "{stdout}");
    // the volume goes back to the renderer's own 30 only after the stream ended, not at the provisional length
    let (restored_at, restored) = *r.volume_sets.last().unwrap();
    assert_eq!(restored, 30, "{:?}", r.volume_sets);
    assert!(
        restored_at >= r.fetch_end.unwrap(),
        "volume restored before the stream ended: {stdout}"
    );
    assert!(stdout.contains("\"volume_restored\": 30"), "{stdout}");
}

#[test]
fn upnp_stream_false_keeps_the_whole_render_and_an_absent_key_streams() {
    let (code, stdout, r, _) = speak_upnp(PACED, r#","stream":false"#, "", &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(!stdout.contains("\"stream\": true"), "{stdout}");
    let fetch = r.fetch.as_ref().unwrap();
    assert_eq!(fetch.content_length, Some(44 + 12 * BLOCK * 2), "{fetch:?}");
    // default on: no key at all
    let (code, stdout, _, _) = speak_upnp(PACED, "", "", &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"stream\": true"), "{stdout}");
    // `--no-stream` beats the default
    let (code, stdout, _, _) = speak_upnp(PACED, "", "", &["--no-stream"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(!stdout.contains("\"stream\": true"), "{stdout}");
}

#[test]
fn upnp_stream_flag_overrides_a_row_that_says_false() {
    let (code, stdout, _, _) = speak_upnp(PACED, r#","stream":false"#, "", &["--stream"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"stream\": true"), "{stdout}");
}

#[test]
fn upnp_stream_that_stalls_ends_named_and_still_restores_the_volume() {
    let (code, stdout, r, t0) =
        speak_upnp(HUNG, r#","stream":true"#, r#","line_stall_ms":300"#, &[]);
    assert_ne!(code, 0, "{stdout}");
    assert!(
        stdout.contains("\"reason\": \"tts_line_stalled\""),
        "{stdout}"
    );
    assert_eq!(r.volume_sets.last().map(|v| v.1), Some(30), "{stdout}");
    assert!(t0.elapsed() < Duration::from_millis(5_000), "{stdout}");
}

#[test]
fn upnp_stream_nobody_fetches_says_so() {
    let s = Scratch::new();
    let (tts_port, _) = fake_tts(PACED);
    let (upnp_port, _state) = fake_upnp(false);
    let rooms = upnp_rooms(&s, tts_port, upnp_port, "", r#","stream":true"#);
    let (code, stdout) = s.run(
        &rooms,
        &[
            "speak",
            "--room",
            "office",
            "--text",
            LINE,
            "--settle-s",
            "0",
        ],
    );
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("\"reason\": \"renderer_did_not_fetch\""),
        "{stdout}"
    );
}

// first byte

#[test]
fn a_voice_with_no_first_audio_ends_the_line_named() {
    let silent = Voice {
        first_ms: 4_000,
        gap_ms: 10,
        blocks: 3,
        hang_ms: 0,
        head_ms: 0,
    };
    let no_head = Voice {
        head_ms: 4_000,
        first_ms: 0,
        ..silent
    };
    for (voice, args, want_code) in [
        (silent, &["--no-stream"][..], 3),
        (silent, &[][..], 3),
        (no_head, &["--no-stream"][..], 3),
        (no_head, &[][..], 3),
    ] {
        let s = Scratch::new();
        let (tts_port, _) = fake_tts(voice);
        let sock = s.dir.join("p.sock");
        let _seen = fake_satellite(sock.clone());
        let rooms = satellite_rooms(&s, tts_port, &sock, r#","first_byte_ms":400"#);
        let mut a = vec!["speak", "--room", "puck", "--text", LINE, "--settle-s", "0"];
        a.extend_from_slice(args);
        let t0 = Instant::now();
        let (code, stdout) = s.run(&rooms, &a);
        let took = t0.elapsed();
        assert_eq!(code, want_code, "{args:?}: {stdout}");
        assert!(
            stdout.contains("\"reason\": \"tts_first_byte_stalled\""),
            "{args:?}: {stdout}"
        );
        assert!(
            took < Duration::from_millis(2_500),
            "{args:?} took {took:?}: {stdout}"
        );
    }
}

#[test]
fn first_byte_zero_turns_the_bound_off_and_a_slow_first_block_within_it_plays() {
    let slow = Voice {
        first_ms: 700,
        ..PACED
    };
    for extra in [r#","first_byte_ms":0"#, r#","first_byte_ms":3000"#, ""] {
        let s = Scratch::new();
        let (tts_port, _) = fake_tts(slow);
        let sock = s.dir.join("p.sock");
        let _seen = fake_satellite(sock.clone());
        let rooms = satellite_rooms(&s, tts_port, &sock, extra);
        let (code, stdout) = s.run(
            &rooms,
            &["speak", "--room", "puck", "--text", LINE, "--settle-s", "0"],
        );
        assert_eq!(code, 0, "{extra}: {stdout}");
    }
}

#[test]
fn first_byte_bound_leaves_a_mid_line_stall_to_the_line_stall() {
    // first block at 200 ms, inside a 400 ms first-byte bound; the hang after it is the line stall's
    let s = Scratch::new();
    let (tts_port, _) = fake_tts(Voice {
        first_ms: 200,
        ..HUNG
    });
    let sock = s.dir.join("p.sock");
    let _seen = fake_satellite(sock.clone());
    let rooms = satellite_rooms(
        &s,
        tts_port,
        &sock,
        r#","first_byte_ms":400,"line_stall_ms":300"#,
    );
    let (_, stdout) = s.run(
        &rooms,
        &[
            "speak",
            "--room",
            "puck",
            "--text",
            LINE,
            "--settle-s",
            "0",
            "--no-stream",
        ],
    );
    assert!(
        stdout.contains("\"reason\": \"tts_line_stalled\""),
        "{stdout}"
    );
}

/// The before/after read: `cargo test -p vulpine-room --test speak_stream -- --ignored --nocapture bench_first_audio`.
/// The fake voice: first block at 184 ms (a real server's p50 from request to first chunk),
/// then 100 ms of audio every 50 ms (twice real time), a 4 s line.
#[test]
#[ignore = "bench: prints the receipt's numbers"]
fn bench_first_audio() {
    let voice = Voice {
        first_ms: 184,
        gap_ms: 50,
        blocks: 40,
        hang_ms: 0,
        head_ms: 0,
    };
    let runs: usize = 20;
    for (label, args) in [("whole", &["--no-stream"][..]), ("stream", &[][..])] {
        let mut firsts = Vec::new();
        for _ in 0..runs {
            let (code, stdout, _, first, end) = speak_once(voice, args);
            assert_eq!(code, 0, "{stdout}");
            firsts.push(first.as_secs_f64() * 1000.0);
            println!(
                "{{\"mode\":\"{label}\",\"first_audio_ms\":{:.1},\"voice_done_ms\":{:.1}}}",
                first.as_secs_f64() * 1000.0,
                end.as_secs_f64() * 1000.0
            );
        }
        firsts.sort_by(f64::total_cmp);
        println!(
            "{{\"mode\":\"{label}\",\"runs\":{runs},\"p50\":{:.1},\"p90\":{:.1},\"max\":{:.1}}}",
            firsts[runs / 2],
            firsts[(runs * 9 / 10).min(runs - 1)],
            firsts[runs - 1]
        );
    }
}

/// The upnp read: `cargo test -p vulpine-room --test speak_stream -- --ignored --nocapture bench_upnp_first_audio`.
/// The same fake voice as `bench_first_audio`; a fake UPnP renderer fetches the clip at `Play` and stamps its first
/// PCM byte; `restore_after_end_ms` is the volume restore's lag behind the stream's last fetched byte.
#[test]
#[ignore = "bench: prints the receipt's numbers"]
fn bench_upnp_first_audio() {
    let voice = Voice {
        first_ms: 184,
        gap_ms: 50,
        blocks: 40,
        hang_ms: 0,
        head_ms: 0,
    };
    let runs: usize = 20;
    for (label, args) in [("whole", &["--no-stream"][..]), ("stream", &[][..])] {
        let mut firsts = Vec::new();
        let mut lags = Vec::new();
        for _ in 0..runs {
            let (code, stdout, r, t0) = speak_upnp(voice, "", "", args);
            assert_eq!(code, 0, "{stdout}");
            let first = r.fetch.as_ref().expect(&stdout).first_pcm.expect(&stdout) - t0;
            let restored = r.volume_sets.last().unwrap().0;
            firsts.push(first.as_secs_f64() * 1000.0);
            lags.push(restored.duration_since(r.fetch_end.unwrap()).as_secs_f64() * 1000.0);
        }
        firsts.sort_by(f64::total_cmp);
        lags.sort_by(f64::total_cmp);
        println!(
            "{{\"mode\":\"{label}\",\"runs\":{runs},\"first_pcm_p50\":{:.1},\"first_pcm_p90\":{:.1},\"first_pcm_max\":{:.1},\"restore_after_end_p50\":{:.1},\"restore_after_end_max\":{:.1}}}",
            firsts[runs / 2],
            firsts[runs * 9 / 10],
            firsts[runs - 1],
            lags[runs / 2],
            lags[runs - 1]
        );
    }
}
