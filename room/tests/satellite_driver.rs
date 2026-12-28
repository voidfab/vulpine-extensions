//! Integration and property tests for `vulpine-room`'s `satellite` driver.

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vulpine_helper_support::best_effort;

const BIN: &str = env!("CARGO_BIN_EXE_vulpine-room");
static SEQ: AtomicU64 = AtomicU64::new(0);

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next_u64() as usize) % items.len()]
    }
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        // Keep path short so Unix socket paths stay well under macOS's 104-byte sun_path cap.
        let _ = tag;
        let dir = std::env::temp_dir().join(format!("vrs-{}-{n}", std::process::id()));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir }
    }

    fn write_rooms(&self, json: &str) -> PathBuf {
        self.write_rooms_named("rooms.json", json)
    }

    fn write_rooms_named(&self, name: &str, json: &str) -> PathBuf {
        let p = self.dir.join(name);
        std::fs::write(&p, json).unwrap();
        p
    }

    fn write_wav(&self, name: &str, pcm_bytes: usize) -> PathBuf {
        let p = self.dir.join(name);
        let mut wav = Vec::with_capacity(44 + pcm_bytes);
        let rate: u32 = 24_000;
        let data_len = pcm_bytes as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + pcm_bytes, 0x11);
        std::fs::write(&p, wav).unwrap();
        p
    }

    fn run(
        &self,
        rooms: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.dir)
            .env("VULPINE_ROOMS_FILE", rooms)
            .env("ROOMCTL_COMPACT", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        best_effort::remove_dir_all(&self.dir);
    }
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path passed to mkfifo(2).
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

fn start_fake_tts() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::clone(&hits);
    let pcm = vec![0x22u8; 12_000];
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            hits2.fetch_add(1, Ordering::SeqCst);
            best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(2))));
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
                if conn.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                head.push(b[0]);
            }
            let head_s = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let clen = head_s
                .split("content-length:")
                .nth(1)
                .and_then(|v| v.split("\r\n").next())
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; clen.min(65536)];
            if !body.is_empty() {
                best_effort::note("read the stream", conn.read_exact(&mut body));
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm.len()
            );
            best_effort::said(conn.write_all(reply.as_bytes()));
            best_effort::said(conn.write_all(&pcm));
        }
    });
    (port, hits)
}

fn fetch_wav_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let Some((hostport, path)) = rest.split_once('/') else {
        return false;
    };
    let Ok(mut conn) = TcpStream::connect(hostport) else {
        return false;
    };
    best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(2))));
    let req = format!("GET /{path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
    if conn.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut resp = Vec::new();
    best_effort::note("read the stream", conn.read_to_end(&mut resp));
    resp.starts_with(b"HTTP/1.0 200") || resp.starts_with(b"HTTP/1.1 200")
}

fn extract_json_str(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\": \"");
    let at = line.find(&pat)? + pat.len();
    let end = line[at..].find('"')?;
    Some(line[at..at + end].to_string())
}

fn start_fake_unix_satellite(
    sock: PathBuf,
    handler: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
) -> (Arc<Mutex<Vec<String>>>, Arc<AtomicUsize>) {
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let seen2 = Arc::clone(&seen);
    let count2 = Arc::clone(&count);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            count2.fetch_add(1, Ordering::SeqCst);
            best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(2))));
            let mut line = Vec::new();
            let mut b = [0u8; 1];
            while line.len() < 65_536 {
                match conn.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if b[0] == b'\n' {
                            break;
                        }
                        line.push(b[0]);
                    }
                }
            }
            let req = String::from_utf8_lossy(&line).into_owned();
            seen2.lock().unwrap().push(req.clone());
            if let Some(resp) = handler(&req) {
                best_effort::said(conn.write_all(resp.as_bytes()));
                best_effort::said(conn.flush());
            } else {
                // Simulate hung server until client times out.
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    });
    (seen, count)
}

fn write_fallback_cli(dir: &Path) -> PathBuf {
    let script = dir.join("fallback.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '{\"ack_ms\": 77, \"via\": \"fallback_cli\"}\\n'\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    script
}

#[test]
fn unix_satellite_probe_speak_play_list_pause_and_full_output() {
    let s = Scratch::new("unix-ok");
    let (tts_port, _) = start_fake_tts();
    let sock = s.dir.join("kitchen.sock");
    let fetched = Arc::new(AtomicUsize::new(0));
    let fetched2 = Arc::clone(&fetched);
    let (seen, _) = start_fake_unix_satellite(sock.clone(), move |req| {
        if req.contains("\"op\": \"status\"") {
            Some("{\"ok\":true,\"connected\":true,\"device\":\"puck-kitchen\\u001b[31m\",\"room\":\"kitchen\",\"state\":\"idle\"}\n".to_string())
        } else {
            if let Some(url) = extract_json_str(req, "url") {
                if fetch_wav_url(&url) {
                    fetched2.fetch_add(1, Ordering::SeqCst);
                }
            }
            Some("{\"ok\":true,\"ack_ms\":412,\"state\":\"audio_completed\\u202e\",\"device\":\"puck-kitchen\"}\n".to_string())
        }
    });
    let rooms = s.write_rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:{tts_port}","voice":"operator"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"kitchen":{{"driver":"satellite","control_socket":"{}","volume":30,"quiet_volume":12,"max_volume":45}}}}}}"#,
        sock.display()
    ));

    // list includes "satellite"
    let (code, stdout, _) = s.run(&rooms, &["list"], &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"satellite\""), "{stdout}");

    // probe reports reachable + online and strips ANSI from device name
    let (code, stdout, _) = s.run(&rooms, &["probe", "--room", "kitchen"], &[]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"ok\": true"), "{stdout}");
    assert!(stdout.contains("\"driver\": \"satellite\""), "{stdout}");
    assert!(stdout.contains("\"transport\": \"unix\""), "{stdout}");
    assert!(stdout.contains("\"reachable\": true"), "{stdout}");
    assert!(stdout.contains("\"online\": true"), "{stdout}");
    assert!(stdout.contains("\"device\": \"puck-kitchen\""), "{stdout}");
    assert!(!stdout.contains("\\u001b"), "{stdout}");

    // speak strips ANSI/bidi in outgoing text, caps quiet volume, gets measured ack & fetches WAV
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "speak",
            "--room",
            "kitchen",
            "--text",
            "\x1b[31m\u{202E}Dinner is ready.\x1b[0m",
            "--quiet",
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"ok\": true"), "{stdout}");
    assert!(stdout.contains("\"driver\": \"satellite\""), "{stdout}");
    assert!(stdout.contains("\"detail\": \"satellite_ack\""), "{stdout}");
    assert!(stdout.contains("\"ms\": 412"), "{stdout}");
    assert!(
        stdout.contains("\"satellite_state\": \"audio_completed\""),
        "{stdout}"
    );
    assert!(!stdout.contains("\\u202e"), "{stdout}");
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
    let last_req = seen.lock().unwrap().last().cloned().unwrap();
    assert!(
        last_req.contains("\"text\": \"Dinner is ready.\""),
        "{last_req}"
    );
    assert!(last_req.contains("\"volume\": 12"), "{last_req}");

    // play --wav with v2 --format json --full-output envelope
    let wav = s.write_wav("chime.wav", 4000);
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "--format",
            "json",
            "--full-output",
            "play",
            "--room",
            "kitchen",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"ok\": true"), "{stdout}");
    assert!(stdout.contains("\"meta\""), "{stdout}");
    assert!(stdout.contains("\"driver\": \"satellite\""), "{stdout}");

    // pause is not supported on satellite (exit 2)
    let (code, stdout, _) = s.run(&rooms, &["pause", "--room", "kitchen"], &[]);
    assert_eq!(code, 2, "{stdout}");
    assert!(stdout.contains("driver satellite cannot pause"), "{stdout}");
}

#[test]
fn loopback_http_satellite_supports_probe_announce_auth_and_blocks_redirects() {
    let s = Scratch::new("http-ok");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw_auth = Arc::new(AtomicUsize::new(0));
    let saw_auth2 = Arc::clone(&saw_auth);
    let secret = "sat-super-secret-token-42";
    let secret2 = secret.to_string();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            best_effort::socket_set(conn.set_read_timeout(Some(Duration::from_secs(2))));
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") && buf.len() < 8192 {
                if conn.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                buf.push(b[0]);
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            if head.contains(&format!("Authorization: Bearer {secret2}")) {
                saw_auth2.fetch_add(1, Ordering::SeqCst);
            }
            let first = head.lines().next().unwrap_or("");
            if first.starts_with("GET /redirect/") {
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                best_effort::said(conn.write_all(resp.as_bytes()));
            } else if first.starts_with("GET /err/") {
                let body = format!("bad {secret2}");
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                best_effort::said(conn.write_all(resp.as_bytes()));
            } else if first.starts_with("GET /api/status ") {
                let body = r#"{"ok":true,"connected":true,"state":"idle","device":"puck-http"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                );
                best_effort::said(conn.write_all(resp.as_bytes()));
            } else {
                let body = r#"{"ok":true,"ack_ms":215,"state":"audio_completed"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                best_effort::said(conn.write_all(resp.as_bytes()));
            }
        }
    });

    let rooms = s.write_rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"kitchen":{{"driver":"satellite","control_url":"http://127.0.0.1:{port}/api","token_env":"SAT_TEST_TOK"}},"redir":{{"driver":"satellite","control_url":"http://127.0.0.1:{port}/redirect"}},"errroom":{{"driver":"satellite","control_url":"http://127.0.0.1:{port}/err","token_env":"SAT_TEST_TOK"}}}}}}"#
    ));

    // Probe (chunked response + auth header)
    let (code, stdout, _) = s.run(
        &rooms,
        &["probe", "--room", "kitchen"],
        &[("SAT_TEST_TOK", secret)],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"transport\": \"http\""), "{stdout}");
    assert!(stdout.contains("\"device\": \"puck-http\""), "{stdout}");

    // Play WAV over loopback HTTP
    let wav = s.write_wav("ping.wav", 2000);
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "play",
            "--room",
            "kitchen",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[("SAT_TEST_TOK", secret)],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"ms\": 215"), "{stdout}");
    assert_eq!(saw_auth.load(Ordering::SeqCst), 2);

    // HTTP 302 redirect is explicitly forbidden
    let (code, stdout, _) = s.run(&rooms, &["probe", "--room", "redir"], &[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains("redirects are forbidden"), "{stdout}");

    // HTTP error redacts bearer token
    let (code, stdout, stderr) = s.run(
        &rooms,
        &["probe", "--room", "errroom"],
        &[("SAT_TEST_TOK", secret)],
    );
    assert_eq!(code, 3, "{stdout}");
    assert!(
        !stdout.contains(secret),
        "secret leaked in stdout: {stdout}"
    );
    assert!(
        !stderr.contains(secret),
        "secret leaked in stderr: {stderr}"
    );
    assert!(stdout.contains("[REDACTED]"), "{stdout}");
}

#[test]
fn offline_satellite_falls_back_cleanly_while_security_refusals_fail_closed() {
    let s = Scratch::new("fallback");
    let fb_cli = write_fallback_cli(&s.dir);
    let wav = s.write_wav("notice.wav", 2000);
    let missing_sock = s.dir.join("absent.sock");

    // 1) Missing socket -> falls back to fallback_room
    let rooms = s.write_rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"kitchen":{{"driver":"satellite","control_socket":"{}","fallback_room":"kitchen-cli"}},"kitchen-cli":{{"driver":"cli","command":["{}","{{url}}"]}},"loop-a":{{"driver":"satellite","control_socket":"{}","fallback_room":"loop-b"}},"loop-b":{{"driver":"satellite","control_socket":"{}"}}}}}}"#,
        missing_sock.display(),
        fb_cli.display(),
        missing_sock.display(),
        missing_sock.display(),
    ));
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "play",
            "--room",
            "kitchen",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"ok\": true"), "{stdout}");
    assert!(stdout.contains("\"fallback_used\": true"), "{stdout}");
    assert!(
        stdout.contains("\"fallback_from\": \"satellite\""),
        "{stdout}"
    );
    assert!(stdout.contains("\"fallback_driver\": \"cli\""), "{stdout}");
    assert!(
        stdout.contains("\"fallback_room\": \"kitchen-cli\""),
        "{stdout}"
    );
    assert!(stdout.contains("\"ms\": 77"), "{stdout}");

    // 2) Bridge explicitly reporting offline -> falls back
    let off_sock = s.dir.join("offline.sock");
    let _ = start_fake_unix_satellite(off_sock.clone(), |_| {
        Some(
            "{\"ok\":false,\"offline\":true,\"connected\":false,\"error\":\"puck disconnected\"}\n"
                .to_string(),
        )
    });
    let rooms_off = s.write_rooms_named(
        "rooms_off.json",
        &format!(
            r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"kitchen":{{"driver":"satellite","control_socket":"{}","fallback_room":"kitchen-cli"}},"kitchen-cli":{{"driver":"cli","command":["{}","{{url}}"]}}}}}}"#,
            off_sock.display(),
            fb_cli.display(),
        ),
    );
    let (code, stdout, _) = s.run(
        &rooms_off,
        &[
            "play",
            "--room",
            "kitchen",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("\"fallback_used\": true"), "{stdout}");

    // 3) Chained satellite->satellite fallback is refused (no recursion)
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "play",
            "--room",
            "loop-a",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains("cannot target another satellite driver"),
        "{stdout}"
    );

    // 4) Symlink control socket MUST fail closed and NEVER trigger fallback
    let real_sock = s.dir.join("real.sock");
    let (_, real_hits) = start_fake_unix_satellite(real_sock.clone(), |_| {
        Some("{\"ok\":true,\"ack_ms\":10}\n".to_string())
    });
    let link_sock = s.dir.join("link.sock");
    symlink(&real_sock, &link_sock).unwrap();
    let rooms_link = s.write_rooms_named(
        "rooms_link.json",
        &format!(
            r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":30}},"targets":{{"kitchen":{{"driver":"satellite","control_socket":"{}","fallback_room":"kitchen-cli"}},"kitchen-cli":{{"driver":"cli","command":["{}","{{url}}"]}}}}}}"#,
            link_sock.display(),
            fb_cli.display(),
        ),
    );
    let (code, stdout, _) = s.run(
        &rooms_link,
        &[
            "play",
            "--room",
            "kitchen",
            "--wav",
            &wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains("refusing symlink control socket"),
        "{stdout}"
    );
    assert!(!stdout.contains("\"fallback_used\""), "{stdout}");
    assert_eq!(real_hits.load(Ordering::SeqCst), 0);
}

#[test]
fn control_socket_security_rejects_fifo_regular_file_and_world_writable() {
    let s = Scratch::new("sock-sec");
    let fifo = s.dir.join("puck.fifo");
    mkfifo(&fifo);
    let regular = s.dir.join("regular.sock");
    std::fs::write(&regular, b"not a socket").unwrap();
    let ww_sock = s.dir.join("ww.sock");
    let _listener = UnixListener::bind(&ww_sock).unwrap();
    std::fs::set_permissions(&ww_sock, std::fs::Permissions::from_mode(0o666)).unwrap();

    let ww_dir = s.dir.join("wwdir");
    std::fs::create_dir_all(&ww_dir).unwrap();
    let ww_dir_sock = ww_dir.join("in_ww.sock");
    let _listener2 = UnixListener::bind(&ww_dir_sock).unwrap();
    std::fs::set_permissions(&ww_dir_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&ww_dir, std::fs::Permissions::from_mode(0o777)).unwrap();

    let rooms = s.write_rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0}},"targets":{{"fifo":{{"driver":"satellite","control_socket":"{}"}},"reg":{{"driver":"satellite","control_socket":"{}"}},"ww":{{"driver":"satellite","control_socket":"{}"}},"wwdir":{{"driver":"satellite","control_socket":"{}"}}}}}}"#,
        fifo.display(),
        regular.display(),
        ww_sock.display(),
        ww_dir_sock.display(),
    ));

    for (room, want) in [
        ("fifo", "not a unix socket"),
        ("reg", "not a unix socket"),
        ("ww", "world-writable control socket"),
        ("wwdir", "world-writable directory"),
    ] {
        let t0 = Instant::now();
        let (code, stdout, _) = s.run(&rooms, &["probe", "--room", room], &[]);
        assert!(t0.elapsed() < Duration::from_secs(2), "blocked on {room}");
        assert_eq!(code, 3, "room={room} stdout={stdout}");
        assert!(stdout.contains(want), "room={room} stdout={stdout}");
    }
}

#[test]
fn announce_timeout_oversized_response_and_empty_or_oversized_payloads_refused() {
    let s = Scratch::new("bounds");
    let (tts_port, tts_hits) = start_fake_tts();
    let hang_sock = s.dir.join("hang.sock");
    let _ = start_fake_unix_satellite(hang_sock.clone(), |_| None);
    let huge_sock = s.dir.join("huge.sock");
    let _ = start_fake_unix_satellite(huge_sock.clone(), |_| {
        Some(format!(
            "{{\"ok\":true,\"pad\":\"{}\"}}\n",
            "A".repeat(70_000)
        ))
    });

    let rooms = s.write_rooms(&format!(
        r#"{{"tts":{{"server":"http://127.0.0.1:{tts_port}","voice":"operator"}},"url_server":{{"bind":"127.0.0.1","port":0}},"targets":{{"hang":{{"driver":"satellite","control_socket":"{}","timeout_s":0.15,"max_text_chars":32,"max_wav_bytes":1024}},"huge":{{"driver":"satellite","control_socket":"{}"}}}}}}"#,
        hang_sock.display(),
        huge_sock.display(),
    ));

    // 1) Empty text after ANSI/bidi stripping -> refused BEFORE TTS (exit 2)
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "speak",
            "--room",
            "hang",
            "--text",
            "\x1b[31m\u{202E}\x07\t  ",
        ],
        &[],
    );
    assert_eq!(code, 2, "{stdout}");
    assert!(stdout.contains("\"reason\": \"empty_text\""), "{stdout}");
    assert_eq!(tts_hits.load(Ordering::SeqCst), 0);

    // 2) Oversized text -> refused BEFORE TTS (exit 2)
    let big_text = "x".repeat(40);
    let (code, stdout, _) = s.run(
        &rooms,
        &["speak", "--room", "hang", "--text", &big_text],
        &[],
    );
    assert_eq!(code, 2, "{stdout}");
    assert!(stdout.contains("\"reason\": \"text_too_long\""), "{stdout}");
    assert_eq!(tts_hits.load(Ordering::SeqCst), 0);

    // 3) Oversized WAV -> refused BEFORE dialing bridge (exit 3)
    let big_wav = s.write_wav("big.wav", 2048);
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "play",
            "--room",
            "hang",
            "--wav",
            &big_wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains("exceeds maximum allowed size"), "{stdout}");

    // 4) Announce timeout enforces bounded wait
    let ok_wav = s.write_wav("ok.wav", 256);
    let t0 = Instant::now();
    let (code, stdout, _) = s.run(
        &rooms,
        &[
            "play",
            "--room",
            "hang",
            "--wav",
            &ok_wav.to_string_lossy(),
            "--settle-s",
            "0",
        ],
        &[],
    );
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains("timed out"), "{stdout}");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "timeout took {:?}",
        t0.elapsed()
    );

    // 5) Oversized bridge response refused cleanly
    let (code, stdout, _) = s.run(&rooms, &["probe", "--room", "huge"], &[]);
    assert_eq!(code, 3, "{stdout}");
    assert!(stdout.contains("exceeds 65536 bytes"), "{stdout}");
}

#[test]
fn property_satellite_rejects_ssrf_and_bad_socket_paths_64_trials() {
    let s = Scratch::new("prop-ssrf");
    let mut rng = SplitMix64(0x9C6F_1D99);
    let bad_urls = [
        "http://169.254.169.254:80/latest",
        "http://192.0.2.1:8080",
        "http://0.0.0.0:8080",
        "https://127.0.0.1:8080",
        "file:///etc/passwd",
        "http://127.0.0.1@192.0.2.1:80",
        "http://[::ffff:127.0.0.1]:8080",
        "http://127.0.0.1:8080/../etc",
        "http://127.0.0.1:0",
        "http://localhost.evil:8080",
    ];
    let bad_socks = [
        "relative.sock",
        "/var/run/../etc/passwd",
        "/var/run/dir/",
        "",
    ];
    for i in 0..64 {
        let target_json = if i % 2 == 0 {
            format!(
                r#"{{"driver":"satellite","control_url":"{}"}}"#,
                rng.pick(&bad_urls)
            )
        } else {
            format!(
                r#"{{"driver":"satellite","control_socket":"{}"}}"#,
                rng.pick(&bad_socks)
            )
        };
        let rooms = s.write_rooms(&format!(
            r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0}},"targets":{{"k":{target_json}}}}}"#
        ));
        let (code, stdout, _) = s.run(&rooms, &["probe", "--room", "k"], &[]);
        assert_eq!(code, 3, "trial={i} target={target_json} stdout={stdout}");
        assert!(stdout.contains("ValueError"), "trial={i} stdout={stdout}");
    }
}
