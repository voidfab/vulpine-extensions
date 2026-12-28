use std::ffi::CString;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use vulpine_helper_support::best_effort;
use vulpine_home::act::ceiling::{ceiling_for, over_in};
use vulpine_home::guard;
use vulpine_home::ha::Rest;
use vulpine_home::net::{urlopen, WebSocket};
use vulpine_home::py::{dict, s};
use vulpine_home::pyjson::{self, str_of};
use vulpine_home::radio;
use vulpine_home::sources::camera_ptz::{self, Ask};
use vulpine_home::sources::ring_snapshot;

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

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("home-{name}"));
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
fn act_ceiling_blocks_nan_inf_case_whitespace_and_overflow_256_trials() {
    let mut rng = SplitMix64(0xF64A_0001);
    let rooms = pyjson::loads(&str_of(
        r#"{"targets":{
            "living-room":{"driver":"sonos_clip","ha_entity":"Media_Player.Living_Room ","max_volume":40},
            "neg-cap":{"driver":"ha","entity":"media_player.quiet_room","max_volume":-999999999999999999999},
            "huge-cap":{"driver":"ha","entity":"media_player.loud_room","max_volume":999999999999999999999}
        }}"#,
    ))
    .unwrap();

    let variants = [
        "media_player.living_room",
        "MEDIA_PLAYER.LIVING_ROOM",
        "  Media_Player.Living_Room\t",
        "\nmedia_player.LIVING_room ",
    ];
    for i in 0..256 {
        let ent = variants[i % variants.len()];
        assert_eq!(
            ceiling_for(&rooms, ent),
            Some(("living-room".to_string(), 40))
        );
        let bad_vol = *rng.pick(&[
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            40.0001,
            80.0,
            1e300,
        ]);
        let refused = over_in(Some(&rooms), ent, bad_vol);
        assert!(refused.is_some(), "bypassed ceiling for vol={bad_vol}");
        assert_eq!(refused.unwrap().1, 40);

        let ok_vol = (rng.next_u64() % 41) as f64;
        assert_eq!(over_in(Some(&rooms), ent, ok_vol), None);
    }

    assert_eq!(
        ceiling_for(&rooms, "media_player.quiet_room"),
        Some(("neg-cap".to_string(), 0))
    );
    assert_eq!(
        ceiling_for(&rooms, "media_player.loud_room"),
        Some(("huge-cap".to_string(), 100))
    );
}

#[test]
fn url_crlf_ha_path_traversal_and_ptz_mqtt_injection_256_trials() {
    let mut rng = SplitMix64(0xF64A_0002);
    let crlf_payloads = [
        "http://127.0.0.1:8123/a\r\nX-Injected: 1",
        "http://127.0.0.1:8123/a\nGET /evil HTTP/1.1",
        "http://127.0.0.1\r\nHost: evil/x",
        "http://127.0.0.1:8123/\0bad",
    ];
    let bad_segments = [
        "../config",
        "light/turn_on",
        "light.a?x=1",
        "light.a#frag",
        "light.a\r\nX: y",
        "light.a b",
        "",
    ];
    let rest = Rest::new("http://127.0.0.1:1", "secret-token-xyz");
    for _ in 0..256 {
        let bad_url = *rng.pick(&crlf_payloads);
        assert!(urlopen(bad_url, "GET", &[], None, 1.0, 1024).is_err());
        assert!(WebSocket::open(bad_url, 1.0).is_err());
        assert!(urlopen(
            "http://127.0.0.1:1/",
            "GET",
            &[("X-Test", "ok\r\nEvil: 1".to_string())],
            None,
            1.0,
            1024
        )
        .is_err());

        let seg = *rng.pick(&bad_segments);
        assert!(rest.state(seg).is_err());
        assert!(rest.call(seg, "turn_on", &dict(vec![])).is_err());
        assert!(rest.call("light", seg, &dict(vec![])).is_err());

        let bad_radio = dict(vec![("url", s(bad_url))]);
        assert_eq!(radio::stream(&bad_radio), None);
    }

    // PTZ MQTT topic wildcard / traversal injection refused as bad_backend.
    let bad_mqtt = ["cam/../../x", "cam+", "cam#", "cam\n", "cam\0", ".."];
    for i in 0..256 {
        let cam = bad_mqtt[i % bad_mqtt.len()];
        let block = pyjson::loads(&str_of(&format!(
            r#"{{"topic_prefix":"frigate","cameras":{{{}: {{"subject":"cam-1","ptz":true}}}}}}"#,
            pyjson::dumps(&s(cam), None)
        )))
        .unwrap();
        let res = camera_ptz::plan(
            &block,
            "cam-1",
            &Ask::Move {
                direction: "left".into(),
                seconds: Some(f64::NAN),
            },
        )
        .unwrap();
        assert_eq!(res.unwrap_err().error, "bad_backend");
    }

    // Ring snapshot NaN wait & traversal subjects never panic or escape.
    let dir = scratch("ring-nan");
    let map = dir.join("home.json");
    std::fs::write(
        &map,
        format!(
            r#"{{"sources":{{"ring":{{"location":"loc","frames_dir":"{}","cameras":{{}}}}}}}}"#,
            dir.display()
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_vulpine-home"))
        .args(["ring-snapshot", "--wait", "nan"])
        .env("VULPINE_HOME_MAP", &map)
        .env("HOMECTL_MAP", &map)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "ring-snapshot --wait nan panicked: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ans = ring_snapshot::answered(
        &dir.to_string_lossy(),
        &["../escape".to_string(), "front-door".to_string()],
        1000.0,
    );
    assert!(ans.fresh.is_empty());
    best_effort::remove_dir_all(&dir);
}

#[test]
fn ring_snapshot_nan_wait_and_guard_symlink_fifo_redaction() {
    let dir = scratch("guard");
    let real = dir.join("real.txt");
    std::fs::write(&real, b"hello").unwrap();
    let link = dir.join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let fifo = dir.join("fifo.txt");
    mkfifo(&fifo);

    assert!(guard::read_regular_bounded(&link.to_string_lossy(), 1024).is_err());
    assert!(guard::read_regular_bounded(&fifo.to_string_lossy(), 1024).is_err());
    assert_eq!(
        guard::read_regular_bounded(&real.to_string_lossy(), 3).unwrap(),
        b"hel"
    );

    guard::write_atomic_0600(&dir.to_string_lossy(), "state.json", b"{}").unwrap();
    let mode = std::fs::metadata(dir.join("state.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert!(guard::write_atomic_0600(&dir.to_string_lossy(), "../escape", b"x").is_err());

    // Live loopback HTTP error redacts HA Bearer token.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let secret = "ha_super_secret_token_987654";
    let srv = std::thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut req = [0u8; 2048];
            best_effort::note("read the stream", conn.read(&mut req));
            let body = format!("rejected Bearer {secret} token=abc123456 \x1b[31m\u{202E}bad");
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            best_effort::said(conn.write_all(resp.as_bytes()));
        }
    });
    let rest = Rest::new(&format!("http://127.0.0.1:{port}"), secret);
    let err = rest.state("light.office").unwrap_err();
    srv.join().unwrap();
    assert!(!err.msg.contains(secret), "token leaked: {}", err.msg);
    assert!(!err.msg.contains("abc123456"), "secret leaked: {}", err.msg);
    assert!(!err.msg.contains('\x1b'), "ANSI leaked: {}", err.msg);
    assert!(!err.msg.contains('\u{202E}'), "bidi leaked: {}", err.msg);

    // 256 randomized secret/ANSI redaction trials.
    let mut rng = SplitMix64(0xF64A_0003);
    let patterns = [
        "\x1b[31mred\x1b[0m",
        "\x1b]0;title\x07ok",
        "\u{202E}rtl",
        "Bearer myTok123456",
        "password=topsecret",
        "sk-abcdefghijklmno",
    ];
    for _ in 0..256 {
        let p = *rng.pick(&patterns);
        let red = guard::redact_secret(p, "myTok123456");
        assert!(!red.contains('\x1b'));
        assert!(!red.contains('\u{202E}'));
        assert!(!red.contains("myTok123456"));
        assert!(!red.contains("topsecret"));
        assert!(!red.contains("sk-abcdefghijklmno"));
    }
    best_effort::remove_dir_all(&dir);
}

#[test]
fn home_conflicting_cl_bad_chunk_ws_ipv6_and_non_finite_guards() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        for resp in [
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nZZZ\r\nabc\r\n0\r\n\r\n",
        ] {
            if let Ok((mut conn, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                best_effort::note("read the stream", conn.read(&mut req));
                best_effort::said(conn.write_all(resp.as_bytes()));
            }
        }
    });
    let url = format!("http://127.0.0.1:{port}/x");
    assert!(vulpine_home::net::urlopen(&url, "GET", &[], None, 2.0, 1024).is_err());
    assert!(vulpine_home::net::urlopen(&url, "GET", &[], None, 2.0, 1024).is_err());
    srv.join().unwrap();

    assert!(vulpine_home::net::WebSocket::open("ws://[::1/api/websocket", 1.0).is_err());
    assert_eq!(
        vulpine_home::isodate::utc_stamp(f64::NAN),
        "1970-01-01T00:00:00Z"
    );
    let mut traffic = vulpine_home::sources::Traffic::new("frigate");
    assert!(traffic.observe(false, f64::NAN).is_none());
}
