use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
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

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n.max(1)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_vulpine-room"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("room-{name}"));
    best_effort::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated path passed to mkfifo.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

#[test]
fn room_play_rejects_fifo_and_env_and_receipts_refuse_symlinks() {
    let dir = scratch("fifo-symlink");
    let rooms = dir.join("rooms.json");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        &rooms,
        r#"{"tts":{"server":"http://127.0.0.1:1","voice":"v"},"url_server":{"bind":"127.0.0.1","port":0,"ttl_s":5},"targets":{"office":{"driver":"ha","entity":"media_player.office","volume":20}}}"#,
    )
    .unwrap();
    let fifo = dir.join("pipe.wav");
    mkfifo(&fifo);

    let out = Command::new(bin())
        .args(["play", "--room", "office", "--wav", &fifo.to_string_lossy()])
        .env_clear()
        .env("VULPINE_ROOMS_FILE", &rooms)
        .env("VULPINE_ROOM_STATE_DIR", &state)
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0), "play must refuse FIFO");

    // Symlinked env file must not be followed to inject HA_LONG_LIVED_TOKEN.
    let secret_file = dir.join("real.env");
    fs::write(
        &secret_file,
        "HA_LONG_LIVED_TOKEN=secret-from-symlink-1234\n",
    )
    .unwrap();
    let env_link = dir.join("link.env");
    symlink(&secret_file, &env_link).unwrap();
    let probe = Command::new(bin())
        .args(["probe", "--room", "office"])
        .env_clear()
        .env("VULPINE_ROOMS_FILE", &rooms)
        .env("VULPINE_ROOM_STATE_DIR", &state)
        .env("VULPINE_ENV_FILE", &env_link)
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
    assert!(
        combined.contains("HA_LONG_LIVED_TOKEN missing"),
        "symlinked env file was followed: {combined}"
    );
}

#[test]
fn room_ha_rejects_entity_path_traversal_and_redacts_token_across_64_trials() {
    let dir = scratch("ha-traversal");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let mut rng = SplitMix64(0xF111_5001);
    let bad_entities = [
        "../config",
        "media_player.a/../../api/config",
        "media_player.a?x=1",
        "media_player.a#frag",
        "media_player.a HTTP/1.1",
        "media_player.a\r\nX-Injected: 1",
    ];
    let rooms = dir.join("rooms.json");
    for _ in 0..64 {
        let bad = *rng.pick(&bad_entities);
        let escaped = bad.replace('\r', "\\r").replace('\n', "\\n");
        fs::write(
            &rooms,
            format!(
                r#"{{"tts":{{"server":"http://127.0.0.1:1","voice":"v"}},"url_server":{{"bind":"127.0.0.1","port":0,"ttl_s":5}},"targets":{{"office":{{"driver":"ha","entity":"{escaped}","volume":20}}}}}}"#
            ),
        )
        .unwrap();
        let out = Command::new(bin())
            .args(["probe", "--room", "office"])
            .env_clear()
            .env("VULPINE_ROOMS_FILE", &rooms)
            .env("VULPINE_ROOM_STATE_DIR", &state)
            .env("HA_LONG_LIVED_TOKEN", "super-secret-ha-token")
            .env("HA_URL", "http://127.0.0.1:1")
            .output()
            .unwrap();
        assert_ne!(out.status.code(), Some(0));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            text.contains("invalid Home Assistant entity id"),
            "traversal not rejected for {bad:?}: {text}"
        );
        assert!(!text.contains("super-secret-ha-token"));
    }

    // Fake HA server echoing token in status reason/error must be redacted.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "echoed-secret-token-9999";
    let tok2 = token.to_string();
    std::thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            best_effort::note("read the stream", conn.read(&mut buf));
            let resp = format!(
                "HTTP/1.1 403 Forbidden {tok2}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tok2}",
                tok2.len()
            );
            best_effort::said(conn.write_all(resp.as_bytes()));
        }
    });
    fs::write(
        &rooms,
        r#"{"tts":{"server":"http://127.0.0.1:1","voice":"v"},"url_server":{"bind":"127.0.0.1","port":0,"ttl_s":5},"targets":{"office":{"driver":"ha","entity":"media_player.office","volume":20}}}"#,
    )
    .unwrap();
    let out = Command::new(bin())
        .args(["probe", "--room", "office"])
        .env_clear()
        .env("VULPINE_ROOMS_FILE", &rooms)
        .env("VULPINE_ROOM_STATE_DIR", &state)
        .env("HA_LONG_LIVED_TOKEN", token)
        .env("HA_URL", format!("http://127.0.0.1:{port}"))
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains(token),
        "HA token leaked in probe error: {combined}"
    );
}
