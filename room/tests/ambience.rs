//! `roomctl ambience` against fake players on loopback — a Home Assistant whose `play_media` makes a
//! "player" fetch the stream, and a UPnP renderer (the Sonos path) that does the same on `Play`. Each test runs the
//! built binary with its own HOME and rooms file; nothing reaches a real speaker.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_vulpine-room");
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// What the fake player saw and did.
#[derive(Debug, Default)]
struct Seen {
    state: String,
    volume: String,
    media: Option<String>,
    calls: Vec<String>,
    /// The bytes the "player" read from the stream, and whether the stream ended.
    fetched: Vec<u8>,
    stream_ended: bool,
    /// The service or action that answers HTTP 500, and how many more times it does.
    fails: Option<(&'static str, u32)>,
}

impl Seen {
    /// Whether `name` answers 500 this time (each such call is in `calls` as `500 <name>`).
    fn fails_now(&mut self, name: &str) -> bool {
        match &mut self.fails {
            Some((which, left)) if *which == name && *left > 0 => {
                *left -= 1;
                self.calls.push(format!("500 {name}"));
                true
            }
            _ => false,
        }
    }
}

type Shared = Arc<Mutex<Seen>>;

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("roomctl-ambience-{tag}-{}-{n}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn rooms(&self, targets: &str) -> PathBuf {
        let path = self.dir.join("rooms.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"url_server": {{"bind": "127.0.0.1"}}, "aliases": {{"bedroom": "guest-bedroom"}}, "targets": {{{targets}}}}}"#
            ),
        )
        .unwrap();
        path
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(BIN)
            .args(args)
            .env("HOME", &self.dir)
            .env("VULPINE_ROOMS_FILE", self.dir.join("rooms.json"))
            .env("HA_LONG_LIVED_TOKEN", "test-only")
            .env_remove("HA_URL")
            .env("ROOMCTL_COMPACT", "1")
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    fn records(&self) -> Vec<String> {
        let dir = self.dir.join(".local/state/vulpine/room-speaker/ambience");
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "json") {
                out.push(std::fs::read_to_string(p).unwrap());
            }
        }
        out
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // stop anything a failed test left running, then clean up
        let _stopped = self.run(&["ambience", "stop"]);
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("could not remove {}: {e}", self.dir.display());
        }
    }
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    done()
}

/// One HTTP request: (method, path, headers, body).
fn read_request(conn: &mut TcpStream) -> Option<(String, String, String, String)> {
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut first = head.split("\r\n").next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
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
    Some((
        method,
        path,
        head,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}

fn respond(conn: &mut TcpStream, content_type: &str, body: &str) {
    let text = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(text.as_bytes()).unwrap();
}

fn respond_500(conn: &mut TcpStream, body: &str) {
    let text = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(text.as_bytes()).unwrap();
}

/// The text between `"key": "` and the next `"`.
fn json_text(body: &str, key: &str) -> Option<String> {
    let at = body.find(&format!("\"{key}\": \""))? + key.len() + 5;
    Some(body[at..].split('"').next()?.to_string())
}

fn json_number(body: &str, key: &str) -> Option<String> {
    let at = body.find(&format!("\"{key}\": "))? + key.len() + 4;
    Some(
        body[at..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect(),
    )
}

/// The "player": fetch `url` and read it to the end, as a speaker would.
fn fetch(url: &str, seen: &Shared) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_at(rest.find('/').unwrap());
    let mut conn = TcpStream::connect(host).unwrap();
    conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).unwrap() == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let mut chunk = [0u8; 8192];
    loop {
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => seen.lock().unwrap().fetched.extend_from_slice(&chunk[..n]),
        }
    }
    seen.lock().unwrap().stream_ended = true;
}

fn start_player(url: String, seen: &Shared) {
    let seen = Arc::clone(seen);
    std::thread::spawn(move || fetch(&url, &seen));
}

/// A fake Home Assistant for `media_player.bedroom`.
fn fake_ha() -> (u16, Shared) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Shared = Arc::new(Mutex::new(Seen {
        state: "idle".to_string(),
        volume: "0.35".to_string(),
        ..Seen::default()
    }));
    let shared = Arc::clone(&seen);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let Some((method, path, _, body)) = read_request(&mut conn) else {
                continue;
            };
            let mut s = shared.lock().unwrap();
            if method == "GET" {
                let media = s
                    .media
                    .as_ref()
                    .map_or("null".to_string(), |m| format!("\"{m}\""));
                let reply = format!(
                    r#"{{"state": "{}", "attributes": {{"volume_level": {}, "media_content_id": {media}}}}}"#,
                    s.state, s.volume
                );
                drop(s);
                respond(&mut conn, "application/json", &reply);
                continue;
            }
            let service = path.rsplit('/').next().unwrap_or("").to_string();
            if s.fails_now(&service) {
                drop(s);
                respond_500(&mut conn, "Internal Server Error");
                continue;
            }
            match service.as_str() {
                "volume_set" => {
                    s.volume = json_number(&body, "volume_level").unwrap();
                    let call = format!("volume_set {}", s.volume);
                    s.calls.push(call);
                }
                "play_media" => {
                    let url = json_text(&body, "media_content_id").unwrap();
                    s.state = "playing".to_string();
                    s.media = Some(url.clone());
                    s.calls.push("play_media".to_string());
                    start_player(url, &shared);
                }
                "media_stop" => {
                    s.state = "idle".to_string();
                    s.calls.push("media_stop".to_string());
                }
                other => s.calls.push(other.to_string()),
            }
            drop(s);
            respond(&mut conn, "application/json", "[]");
        }
    });
    (port, seen)
}

/// A fake UPnP renderer (the Sonos path: description, AVTransport, RenderingControl).
fn fake_upnp() -> (u16, Shared) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Shared = Arc::new(Mutex::new(Seen {
        state: "STOPPED".to_string(),
        volume: "31".to_string(),
        ..Seen::default()
    }));
    let shared = Arc::clone(&seen);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let Some((_, path, head, body)) = read_request(&mut conn) else {
                continue;
            };
            if path == "/xml/device_description.xml" {
                respond(
                    &mut conn,
                    "text/xml",
                    "<root><device><serviceList>\
                     <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/MediaRenderer/AVTransport/Control</controlURL></service>\
                     <service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/MediaRenderer/RenderingControl/Control</controlURL></service>\
                     </serviceList></device></root>",
                );
                continue;
            }
            let action = head
                .split("\r\n")
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("soapaction").then(|| {
                        v.trim()
                            .trim_matches('"')
                            .rsplit('#')
                            .next()
                            .map(str::to_string)
                    })?
                })
                .unwrap_or_default();
            let tag = |name: &str| -> Option<String> {
                let open = format!("<{name}>");
                let at = body.find(&open)? + open.len();
                Some(body[at..].split(&format!("</{name}>")).next()?.to_string())
            };
            let mut s = shared.lock().unwrap();
            if s.fails_now(&action) {
                drop(s);
                respond_500(
                    &mut conn,
                    "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>701</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>",
                );
                continue;
            }
            let reply = match action.as_str() {
                "GetTransportInfo" => {
                    format!("<CurrentTransportState>{}</CurrentTransportState>", s.state)
                }
                "GetVolume" => format!("<CurrentVolume>{}</CurrentVolume>", s.volume),
                "GetMediaInfo" => format!(
                    "<CurrentURI>{}</CurrentURI>",
                    s.media.clone().unwrap_or_default()
                ),
                "SetVolume" => {
                    s.volume = tag("DesiredVolume").unwrap();
                    let call = format!("SetVolume {}", s.volume);
                    s.calls.push(call);
                    String::new()
                }
                "SetAVTransportURI" => {
                    s.media = tag("CurrentURI");
                    s.calls.push("SetAVTransportURI".to_string());
                    String::new()
                }
                "Play" => {
                    s.state = "PLAYING".to_string();
                    s.calls.push("Play".to_string());
                    start_player(s.media.clone().unwrap(), &shared);
                    String::new()
                }
                other => {
                    if other == "Stop" {
                        s.state = "STOPPED".to_string();
                    }
                    s.calls.push(other.to_string());
                    String::new()
                }
            };
            drop(s);
            respond(
                &mut conn,
                "text/xml",
                &format!("<s:Envelope><s:Body><u:R>{reply}</u:R></s:Body></s:Envelope>"),
            );
        }
    });
    (port, seen)
}

fn ha_room(port: u16) -> String {
    format!(
        r#""guest-bedroom": {{"driver": "ha", "entity": "media_player.bedroom", "ha_url": "http://127.0.0.1:{port}", "mode": "announce", "volume": 20, "wav_rate": 8000, "ambience_lead_s": 1}}, "kitchen-echo": {{"driver": "alexa", "entity": "media_player.echo"}}"#
    )
}

fn samples(fetched: &[u8]) -> Vec<i16> {
    fetched[44..]
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

fn peak(s: &[i16]) -> u16 {
    s.iter().map(|x| x.unsigned_abs()).max().unwrap_or(0)
}

#[test]
fn the_timer_runs_out_the_sound_fades_and_the_player_is_put_back() {
    let home = Home::new("timer");
    let (port, seen) = fake_ha();
    home.rooms(&ha_room(port));
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "rain",
        "--minutes",
        "0.05",
        "--fade-s",
        "1",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""state": "playing""#), "{out}");
    assert!(out.contains(r#""detail": "stream_fetch""#), "{out}");
    assert!(
        out.contains("Rain in the guest bedroom for 3 seconds, fading out over the last 1 second."),
        "{out}"
    );
    assert!(
        !out.contains("media_player"),
        "the receipt names no entity: {out}"
    );
    assert!(wait_until(Duration::from_secs(15), || {
        home.run(&["ambience", "status"])
            .1
            .contains(r#""state": "finished""#)
    }));
    let s = seen.lock().unwrap();
    assert!(s.stream_ended);
    // the whole stream: the header plus 3 s of 8 kHz mono 16-bit
    assert_eq!(s.fetched.len(), 44 + 3 * 8_000 * 2);
    assert_eq!(&s.fetched[0..4], b"RIFF");
    let pcm = samples(&s.fetched);
    let middle = peak(&pcm[8_000..16_000]);
    let tail = peak(&pcm[pcm.len() - 400..]);
    assert!(middle > 1_000, "audible in the middle: {middle}");
    assert!(tail < middle / 20, "faded at the end: {tail} vs {middle}");
    assert_eq!(
        s.calls,
        [
            "volume_set 0.2",
            "play_media",
            "media_stop",
            "volume_set 0.35"
        ],
        "set, play, stop at the end, volume back"
    );
    let (_, status) = home.run(&["ambience", "status"]);
    assert!(status.contains(r#""playing": 0"#), "{status}");
    assert!(status.contains("No ambience is playing."), "{status}");
}

#[test]
fn stop_fades_the_player_out_stops_it_and_restores_the_volume() {
    let home = Home::new("stop");
    let (port, seen) = fake_ha();
    home.rooms(&ha_room(port));
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "guest bedroom",
        "--sound",
        "waves",
        "--minutes",
        "1",
    ]);
    assert_eq!(code, 0, "{out}");
    let (_, status) = home.run(&["ambience", "status"]);
    assert!(status.contains("Waves in the guest bedroom: "), "{status}");
    assert!(status.contains(" left."), "{status}");
    // "stop the rain" while waves play stops nothing
    let (code, none) = home.run(&["ambience", "stop", "--sound", "rain"]);
    assert_eq!(code, 0);
    assert!(none.contains("No ambience is playing."), "{none}");
    let (code, stopped) = home.run(&["ambience", "stop", "--sound", "ocean"]);
    assert_eq!(code, 0, "{stopped}");
    assert!(
        stopped.contains("Stopped the waves in the guest bedroom."),
        "{stopped}"
    );
    assert!(stopped.contains(r#""stop_reason": "asked""#), "{stopped}");
    let s = seen.lock().unwrap();
    assert_eq!(s.calls.first().map(String::as_str), Some("volume_set 0.2"));
    assert!(
        s.calls.ends_with(&[
            "volume_set 0.0".to_string(),
            "media_stop".to_string(),
            "volume_set 0.35".to_string()
        ]),
        "{:?}",
        s.calls
    );
    let ramp: Vec<&String> = s
        .calls
        .iter()
        .filter(|c| c.starts_with("volume_set"))
        .collect();
    assert!(ramp.len() >= 7, "a ramp, not a cut: {ramp:?}");
    assert!(
        s.fetched.len() < 44 + 60 * 8_000 * 2,
        "the stream ended early"
    );
}

#[test]
fn a_killed_timer_reads_as_lost_and_says_so() {
    let home = Home::new("lost");
    let (port, _seen) = fake_ha();
    home.rooms(&ha_room(port));
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "brown",
        "--minutes",
        "1",
    ]);
    assert_eq!(code, 0, "{out}");
    let record = home.records().pop().unwrap();
    let pid = record
        .split("\"pid\": ")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    let killed = Command::new("/bin/kill")
        .args(["-9", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    assert!(wait_until(Duration::from_secs(5), || {
        home.run(&["ambience", "status"])
            .1
            .contains(r#""state": "lost""#)
    }));
    let (_, status) = home.run(&["ambience", "status"]);
    assert!(
        status.contains("The brown noise in the guest bedroom stopped early: its timer was lost."),
        "{status}"
    );
}

#[test]
fn a_sonos_room_plays_through_upnp_and_a_new_sound_replaces_the_old() {
    let home = Home::new("upnp");
    let (port, seen) = fake_upnp();
    home.rooms(&format!(
        r#""guest-bedroom": {{"driver": "sonos_clip", "host": "127.0.0.1", "upnp_port": {port}, "volume": 25, "wav_rate": 8000, "ambience_lead_s": 1}}"#
    ));
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "rain",
        "--minutes",
        "1",
        "--volume",
        "15",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""driver": "upnp""#), "{out}");
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "pink",
        "--minutes",
        "2",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""replaced": ["rain"]"#), "{out}");
    let (_, status) = home.run(&["ambience", "status"]);
    assert!(status.contains(r#""playing": 1"#), "{status}");
    assert!(status.contains(r#""stop_reason": "replaced""#), "{status}");
    let (code, stopped) = home.run(&["ambience", "stop", "--room", "bedroom"]);
    assert_eq!(code, 0, "{stopped}");
    let s = seen.lock().unwrap();
    assert_eq!(
        s.calls.iter().filter(|c| *c == "Play").count(),
        2,
        "{:?}",
        s.calls
    );
    assert_eq!(s.calls.first().map(String::as_str), Some("SetVolume 15"));
    assert_eq!(
        s.calls.last().map(String::as_str),
        Some("SetVolume 31"),
        "{:?}",
        s.calls
    );
}

fn sonos_room(port: u16) -> String {
    format!(
        r#""guest-bedroom": {{"driver": "sonos_clip", "host": "127.0.0.1", "upnp_port": {port}, "volume": 25, "wav_rate": 8000, "ambience_lead_s": 1}}"#
    )
}

fn start_rain(home: &Home) -> (i32, String) {
    home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "rain",
        "--minutes",
        "1",
    ])
}

/// (2026-11-28): a speaker that answers 500 once, then 200, plays.
#[test]
fn one_500_from_the_speaker_is_tried_again_and_the_sound_plays() {
    for action in ["SetAVTransportURI", "Play"] {
        let home = Home::new("upnp-500-once");
        let (port, seen) = fake_upnp();
        seen.lock().unwrap().fails = Some((action, 1));
        home.rooms(&sonos_room(port));
        let (code, out) = start_rain(&home);
        assert_eq!(code, 0, "{action}: {out}");
        assert!(out.contains(r#""state": "playing""#), "{action}: {out}");
        let calls = seen.lock().unwrap().calls.clone();
        let count = |name: &str| calls.iter().filter(|c| *c == name).count();
        assert_eq!(count(&format!("500 {action}")), 1, "{calls:?}");
        assert_eq!(count(action), 1, "one retry, not a second play: {calls:?}");
    }
    let home = Home::new("ha-500-once");
    let (port, seen) = fake_ha();
    seen.lock().unwrap().fails = Some(("play_media", 1));
    home.rooms(&ha_room(port));
    let (code, out) = start_rain(&home);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""state": "playing""#), "{out}");
}

/// A 500 that stands is tried twice, no more, and the error says who answered it.
#[test]
fn a_500_that_stands_names_the_hop_that_failed() {
    let home = Home::new("upnp-500");
    let (port, seen) = fake_upnp();
    seen.lock().unwrap().fails = Some(("SetAVTransportURI", 9));
    home.rooms(&sonos_room(port));
    let (code, out) = start_rain(&home);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains(
            "HTTP Error 500: Internal Server Error (from the speaker, SetAVTransportURI, UPnP error 701, tried twice)"
        ),
        "{out}"
    );
    assert!(!out.contains("127.0.0.1"), "no address: {out}");
    let tried = seen
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| *c == "500 SetAVTransportURI")
        .count();
    assert_eq!(tried, 2);

    let home = Home::new("ha-500");
    let (port, seen) = fake_ha();
    seen.lock().unwrap().fails = Some(("play_media", 9));
    home.rooms(&ha_room(port));
    let (code, out) = start_rain(&home);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains("(from Home Assistant, play_media, tried twice)"),
        "{out}"
    );
}

#[test]
fn refusals_name_the_problem_and_never_play() {
    let home = Home::new("refuse");
    let (port, seen) = fake_ha();
    home.rooms(&ha_room(port));
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "thunder",
        "--minutes",
        "5",
    ]);
    assert_eq!(code, 2);
    assert!(
        out.contains("unknown sound") && out.contains(r#""sounds": ["rain""#),
        "{out}"
    );
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "bedroom",
        "--sound",
        "rain",
        "--minutes",
        "900",
    ]);
    assert_eq!(code, 2, "{out}");
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "kitchen-echo",
        "--sound",
        "rain",
        "--minutes",
        "5",
    ]);
    assert_eq!(code, 2);
    assert!(out.contains("an Echo speaks text only"), "{out}");
    let (code, out) = home.run(&[
        "ambience",
        "start",
        "--room",
        "attic",
        "--sound",
        "rain",
        "--minutes",
        "5",
    ]);
    assert_eq!(code, 2);
    assert!(out.contains("unknown room"), "{out}");
    let (code, out) = home.run(&["ambience", "sounds"]);
    assert_eq!(code, 0);
    assert!(out.contains("brown-noise") && out.contains("MIT"), "{out}");
    let (code, out) = home.run(&["ambience", "--format", "json", "--full-output", "status"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.starts_with(r#"{"ok": true, "data": {"#), "{out}");
    assert!(seen.lock().unwrap().calls.is_empty());
    assert!(
        !Path::new(&home.dir.join(".local/state/vulpine/room-speaker/ambience")).exists()
            || home.records().is_empty()
    );
}

#[test]
fn sleep_preset_and_per_room_defaults_run_without_explicit_minutes() {
    let home = Home::new("preset");
    let (port, _seen) = fake_ha();
    home.rooms(&format!(
        r#""guest-bedroom": {{"driver": "ha", "entity": "media_player.bedroom", "ha_url": "http://127.0.0.1:{port}", "ambience_minutes": 40, "ambience_volume": 16, "wav_rate": 8000, "ambience_lead_s": 1}}"#
    ));
    let (code, out) = home.run(&[
        "ambience", "start", "--room", "bedroom", "--sound", "rain", "--preset", "sleep",
    ]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""duration_s": 2400"#), "{out}");
    assert!(out.contains(r#""fade_s": 600"#), "{out}");
    assert!(out.contains(r#""volume": 16"#), "{out}");
    assert!(
        out.contains(
            "Rain in the guest bedroom for 40 minutes, fading out over the last 10 minutes."
        ),
        "{out}"
    );
    let (code, _) = home.run(&["ambience", "stop", "--room", "bedroom"]);
    assert_eq!(code, 0);
}
