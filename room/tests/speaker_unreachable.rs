//! A Sonos that has left the network must not hold every speak to it for the 6 s websocket
//! bound, then failed as a bare "timeout: timed out". A speaker that answers no dial is now told in the dial bound
//! (1.5 s) as `speaker_unreachable` with one short clause, and a speaker whose address moved is looked for once by
//! its own name before the speak fails. Everything here is loopback fakes: a closed port, a fake SSDP answer, a fake
//! device description and a port that counts who dials it. Nothing reaches a real speaker or the network.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use vulpine_helper_support::best_effort;

const BIN: &str = env!("CARGO_BIN_EXE_vulpine-room");
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A TTS server that renders 9600 bytes of speech for any voice.
fn fake_tts() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            drain_request(&mut conn);
            respond(&mut conn, "application/octet-stream", &[1u8; 9600]);
        }
    });
    port
}

fn drain_request(conn: &mut TcpStream) {
    best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(5))));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).to_lowercase();
    let len = text
        .lines()
        .find_map(|l| {
            l.strip_prefix("content-length:")?
                .trim()
                .parse::<usize>()
                .ok()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    best_effort::note("read the stream", conn.read_exact(&mut body));
}

fn respond(conn: &mut TcpStream, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    best_effort::said(conn.write_all(head.as_bytes()));
    best_effort::said(conn.write_all(body));
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// A player's port that counts who dials it and hangs up.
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

/// A fake discovery: one SSDP answer pointing at a fake device description that names `room_name`.
fn fake_discovery(room_name: &'static str) -> String {
    let description = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = description.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut conn in description.incoming().flatten() {
            drain_request(&mut conn);
            let body = format!(
                "<root><device><roomName>{room_name}</roomName><UDN>uuid:RINCON_FAKE01400</UDN></device></root>"
            );
            respond(&mut conn, "text/xml", body.as_bytes());
        }
    });
    let ssdp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let ssdp_addr = ssdp.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((_, from)) = ssdp.recv_from(&mut buf) {
            let reply = format!(
                "HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:{http_port}/xml/device_description.xml\r\nST: urn:schemas-upnp-org:device:ZonePlayer:1\r\n\r\n"
            );
            best_effort::note("answer the search", ssdp.send_to(reply.as_bytes(), from));
        }
    });
    ssdp_addr
}

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(tts_port: u16, target: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("roomctl-unreach-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("rooms.json"),
            format!(
                r#"{{"tts": {{"server": "http://127.0.0.1:{tts_port}", "voice": "operator"}}, "url_server": {{"bind": "127.0.0.1", "port": 0}}, "targets": {{"kitchen": {target}}}}}"#
            ),
        )
        .unwrap();
        Self { dir }
    }

    fn speak(&self, env: &[(&str, String)]) -> (i32, String, Duration) {
        let started = Instant::now();
        let mut command = Command::new(BIN);
        command
            .args([
                "speak",
                "--room",
                "kitchen",
                "--text",
                "Dinner is ready.",
                "--settle-s",
                "0",
                "--no-stream",
            ])
            .env("HOME", &self.dir)
            .env("VULPINE_ROOMS_FILE", self.dir.join("rooms.json"))
            .env("ROOMCTL_COMPACT", "1");
        for (k, v) in env {
            command.env(k, v);
        }
        let out = command.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            started.elapsed(),
        )
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        best_effort::remove_dir_all(&self.dir);
    }
}

fn sonos(port: u16, extra: &str) -> String {
    format!(
        r#"{{"driver": "sonos_clip", "host": "127.0.0.1", "port": {port}, "volume": 20{extra}}}"#
    )
}

#[test]
fn a_closed_port_is_speaker_unreachable_fast_in_one_clause() {
    let home = Home::new(fake_tts(), &sonos(closed_port(), ""));
    let (code, stdout, took) = home.speak(&[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains(r#""reason": "speaker_unreachable""#),
        "{stdout}"
    );
    assert!(
        stdout.contains(r#""error": "the kitchen speaker is not answering""#),
        "{stdout}"
    );
    assert!(!stdout.contains("timed out"), "{stdout}");
    assert!(
        took < Duration::from_millis(3000),
        "within the dial bound, took {took:?}"
    );
}

#[test]
fn a_moved_speaker_is_found_once_by_its_name_and_the_speak_goes_there() {
    let (player, dialled) = counting_player();
    let ssdp = fake_discovery("Dining Room");
    let target = sonos(
        closed_port(),
        r#", "label": "Kitchen — Sonos (Sonos/HA name: Dining Room)""#,
    );
    let home = Home::new(fake_tts(), &target);
    let (_code, stdout, _) = home.speak(&[
        ("VULPINE_ROOMCTL_SSDP_ADDR", ssdp),
        ("VULPINE_ROOMCTL_SONOS_WS_PORT", player.to_string()),
    ]);
    assert!(
        dialled.load(Ordering::SeqCst) > 0,
        "the new address was dialled: {stdout}"
    );
    assert!(!stdout.contains("speaker_unreachable"), "{stdout}");
}

#[test]
fn another_speakers_answer_is_not_taken_for_ours() {
    let (player, dialled) = counting_player();
    let ssdp = fake_discovery("Garage");
    let target = sonos(closed_port(), r#", "sonos_name": "Dining Room""#);
    let home = Home::new(fake_tts(), &target);
    let (code, stdout, _) = home.speak(&[
        ("VULPINE_ROOMCTL_SSDP_ADDR", ssdp),
        ("VULPINE_ROOMCTL_SONOS_WS_PORT", player.to_string()),
    ]);
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains(r#""reason": "speaker_unreachable""#),
        "{stdout}"
    );
    assert_eq!(dialled.load(Ordering::SeqCst), 0);
}
