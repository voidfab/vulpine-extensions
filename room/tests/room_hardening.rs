use std::ffi::CString;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use vulpine_helper_support::best_effort;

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

fn bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_vulpine-room"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("room-{name}"));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path for mkfifo.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

#[test]
fn room_ambience_cli_rejects_traversal_flags_nan_inf_256_trials() {
    let dir = scratch("cli");
    let rooms = dir.join("rooms.json");
    std::fs::write(
        &rooms,
        r#"{"tts":{"server":"http://127.0.0.1:1","voice":"operator"},
            "url_server":{"bind":"127.0.0.1","port":0,"ttl_s":60},
            "targets":{"office":{"driver":"upnp","host":"127.0.0.1","max_volume":40}}}"#,
    )
    .unwrap();
    let mut rng = SplitMix64(0xF64D_0001);
    let bad_ids = ["../escape", "a/b", "", "-flag", "--id", "amb.dot", "amb..x"];
    let bad_mins = ["nan", "inf", "-inf", "0", "-5", "481", "1e999"];
    let bad_vols = ["-1", "101", "41", "nan", "inf", "999999999999999999999"];

    for i in 0..256 {
        let (sub_args, want_code): (Vec<&str>, i32) = match i % 3 {
            0 => (vec!["ambience", "serve", "--id", *rng.pick(&bad_ids)], 2),
            1 => (
                vec![
                    "ambience",
                    "start",
                    "--room",
                    "office",
                    "--sound",
                    "rain",
                    "--minutes",
                    *rng.pick(&bad_mins),
                ],
                2,
            ),
            _ => (
                vec![
                    "ambience",
                    "start",
                    "--room",
                    "office",
                    "--sound",
                    "rain",
                    "--minutes",
                    "5",
                    "--volume",
                    *rng.pick(&bad_vols),
                ],
                2,
            ),
        };
        let out = Command::new(bin())
            .args(&sub_args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir)
            .env("VULPINE_ROOMS_FILE", &rooms)
            .env("VULPINE_STATE_DIR", &dir)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(want_code), "args={sub_args:?}");
    }
    best_effort::remove_dir_all(&dir);
}

#[test]
fn room_ambience_store_ignores_symlinks_and_fifos_without_blocking() {
    let dir = scratch("store-toctou");
    let amb_dir = dir.join(".local/state/vulpine/room-speaker/ambience");
    std::fs::create_dir_all(&amb_dir).unwrap();
    let target = dir.join("outside.json");
    std::fs::write(&target, b"{\"id\":\"amb-outside\"}").unwrap();
    std::os::unix::fs::symlink(&target, amb_dir.join("amb-link.json")).unwrap();
    mkfifo(&amb_dir.join("amb-fifo.json"));
    mkfifo(&amb_dir.join("amb-fifo.stop"));

    let out = Command::new(bin())
        .args(["ambience", "status"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"playing\": 0") || stdout.contains("\"playing\":0"),
        "{stdout}"
    );
    assert!(!stdout.contains("amb-outside"), "{stdout}");

    // render --out must refuse pre-existing symlink without touching target.
    let link_out = dir.join("out.pcm");
    let sentinel = dir.join("sentinel.txt");
    std::fs::write(&sentinel, b"keep").unwrap();
    std::os::unix::fs::symlink(&sentinel, &link_out).unwrap();
    let rooms = dir.join("rooms.json");
    std::fs::write(
        &rooms,
        r#"{"tts":{"server":"http://127.0.0.1:1","voice":"operator"},"targets":{}}"#,
    )
    .unwrap();
    let _ = Command::new(bin())
        .args([
            "render",
            "--text",
            "hello",
            "--out",
            &link_out.to_string_lossy(),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .env("VULPINE_ROOMS_FILE", &rooms)
        .output()
        .unwrap();
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
    best_effort::remove_dir_all(&dir);
}

#[test]
fn room_ambience_serve_http_bounds_416_and_431() {
    let dir = scratch("serve-http");
    let amb_dir = dir.join(".local/state/vulpine/room-speaker/ambience");
    std::fs::create_dir_all(&amb_dir).unwrap();
    std::fs::set_permissions(&amb_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Fake Home Assistant endpoint: returns state on GET and captures media_content_id on play_media.
    let ha = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ha_port = ha.local_addr().unwrap().port();
    best_effort::socket_set(ha.set_nonblocking(true));
    let (url_tx, url_rx) = std::sync::mpsc::channel::<String>();
    let ha_t = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut handled = 0;
        while handled < 8 && std::time::Instant::now() < deadline {
            let Ok((mut conn, _)) = ha.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                continue;
            };
            handled += 1;
            best_effort::socket_set(conn.set_nonblocking(false));
            best_effort::socket_set(conn.set_read_timeout(Some(std::time::Duration::from_secs(2))));
            let mut req_bytes = Vec::new();
            let mut b = [0u8; 1];
            while !req_bytes.ends_with(b"\r\n\r\n") && req_bytes.len() < 16384 {
                if conn.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                req_bytes.push(b[0]);
            }
            let head = String::from_utf8_lossy(&req_bytes).into_owned();
            let clen: usize = head
                .split("\r\n")
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            let mut body_bytes = vec![0u8; clen.min(65536)];
            if !body_bytes.is_empty() {
                best_effort::note("read the stream", conn.read_exact(&mut body_bytes));
            }
            let req = format!("{head}{}", String::from_utf8_lossy(&body_bytes));
            if let Some(at) = req.find("http://127.0.0.1:") {
                if let Some(end) = req[at..].find('"') {
                    drop(url_tx.send(req[at..at + end].to_string()));
                }
            }
            let body = if head.starts_with("GET ") {
                r#"{"state":"idle","attributes":{"volume_level":0.25,"media_content_id":null}}"#
            } else {
                "[]"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            best_effort::said(conn.write_all(resp.as_bytes()));
        }
    });

    let rooms = dir.join("rooms.json");
    std::fs::write(
        &rooms,
        format!(
            r#"{{"url_server":{{"bind":"127.0.0.1","advertise":"127.0.0.1","ambience_port":0}},
                "targets":{{"office":{{"driver":"ha","ha_url":"http://127.0.0.1:{ha_port}","entity":"media_player.office"}}}}}}"#
        ),
    )
    .unwrap();
    let id = "amb-fv64http01";
    let play_json = format!(
        r#"{{"id":"{id}","room":"office","sound":"rain","driver":"ha",
            "target":{{"driver":"ha","ha_url":"http://127.0.0.1:{ha_port}","entity":"media_player.office"}},
            "duration_ms":60000,"fade_s":1,"volume":20,"rate":8000,"created_at_ms":1,"state":"starting","handed_over":false}}"#
    );
    let rec = amb_dir.join(format!("{id}.json"));
    std::fs::write(&rec, play_json).unwrap();
    std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut child = Command::new(bin())
        .args(["ambience", "serve", "--id", id])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .env("VULPINE_ROOMS_FILE", &rooms)
        .env("HA_LONG_LIVED_TOKEN", "test-only")
        .spawn()
        .unwrap();

    let url = url_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("expected ambience server URL from HA play_media");
    let rest = url.strip_prefix("http://").expect("http url");
    let (addr, path) = rest.split_once('/').expect("url path");
    // 1) Oversized header -> 431.
    let mut s = TcpStream::connect(addr).expect("connect ambience server for 431");
    best_effort::socket_set(s.set_read_timeout(Some(std::time::Duration::from_secs(2))));
    let big = format!(
        "GET /{path} HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
        "A".repeat(9000)
    );
    s.write_all(big.as_bytes()).unwrap();
    let mut resp = [0u8; 256];
    let n = s.read(&mut resp).unwrap_or(0);
    let txt = String::from_utf8_lossy(&resp[..n]);
    assert!(txt.starts_with("HTTP/1.1 431"), "{txt}");
    drop(s);
    // 2) Range past end -> 416.
    let mut s = TcpStream::connect(addr).expect("connect ambience server for 416");
    best_effort::socket_set(s.set_read_timeout(Some(std::time::Duration::from_secs(2))));
    let req = format!("GET /{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=999999999-\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = [0u8; 256];
    let n = s.read(&mut resp).unwrap_or(0);
    let txt = String::from_utf8_lossy(&resp[..n]);
    assert!(txt.starts_with("HTTP/1.1 416"), "{txt}");
    drop(s);
    best_effort::note("stop the child", child.kill());
    best_effort::note("reap the child", child.wait());
    best_effort::joined("join the thread", ha_t.join());
    best_effort::remove_dir_all(&dir);
}
