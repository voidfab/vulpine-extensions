use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use vulpine_helper_support::best_effort;
use vulpine_home::guard;
use vulpine_home::mqtt::Subscriber;
use vulpine_home::net;
use vulpine_home::pyjson::{self, str_of};
use vulpine_home::pytime::Clock;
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

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n.max(1)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn secret(&mut self) -> String {
        const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let len = 14 + self.below(18);
        (0..len).map(|_| char::from(*self.pick(ALPHA))).collect()
    }
}

#[test]
fn home_redact_secret_never_leaks_bearer_or_userinfo_across_256_trials() {
    let mut rng = SplitMix64(0xF111_4001);
    let schemes = ["Bearer", "bearer", "Basic", "Token", "Digest"];
    let esc = ["\x1b[31m", "\x1b]0;x\x07", "\u{202E}", "\u{2066}", "\x00"];
    for _ in 0..256 {
        let tok = rng.secret();
        let scheme = *rng.pick(&schemes);
        let noise = *rng.pick(&esc);
        let cases = [
            format!("Authorization: {scheme} {tok} {noise}"),
            format!("https://admin:{tok}@127.0.0.1:8123/api/states"),
            format!("x-api-key: {tok} password={tok} sk-{tok}"),
        ];
        for raw in cases {
            let out = guard::redact_secret(&raw, "other-secret");
            assert!(!out.contains(&tok), "leaked token in: {out:?}");
            assert!(!out.contains('\x1b'));
            assert!(!out.contains('\u{202E}'));
            assert!(!out.contains('\x00'));
        }
    }
}

#[test]
fn home_http_chunked_cap_and_host_userinfo_strip_and_header_validation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut req = [0u8; 4096];
        let n = conn.read(&mut req).unwrap();
        drop(tx.send(String::from_utf8_lossy(&req[..n]).into_owned()));
        // Declare a 4 GiB chunk, send 8 KiB, then close: client must cap at 128 bytes.
        drop(conn.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffff\r\n"));
        drop(conn.write_all(&vec![b'A'; 8192]));
    });

    let url = format!("http://user:supersecret@{}:{port}/ok", "127.0.0.1");
    let (status, body) = net::urlopen(&url, "GET", &[], None, 5.0, 128).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body.len(), 128);
    let sent_req = rx.recv().unwrap();
    assert!(
        !sent_req.contains("supersecret"),
        "Host header leaked URL credentials: {sent_req}"
    );

    let mut rng = SplitMix64(0xF111_4002);
    let bad_chars = [" ", "\t", "\r", "\n", "\x00"];
    for _ in 0..256 {
        let bad = *rng.pick(&bad_chars);
        let bad_url = format!("http://127.0.0.1:{port}/a{bad}b");
        assert!(net::urlopen(&bad_url, "GET", &[], None, 1.0, 64).is_err());
        let bad_method = format!("G{bad}ET");
        assert!(net::urlopen(
            &format!("http://127.0.0.1:{port}/"),
            &bad_method,
            &[],
            None,
            1.0,
            64
        )
        .is_err());
        let bad_hdr = format!("X-Test{bad}:");
        assert!(net::urlopen(
            &format!("http://127.0.0.1:{port}/"),
            "GET",
            &[(&bad_hdr, "v".into())],
            None,
            1.0,
            64
        )
        .is_err());
    }

    // Extreme finite/NaN timeouts must never panic.
    let mut clock = Clock::new(None).unwrap();
    clock.sleep(f64::NAN);
    clock.sleep(-1.0);
    clock.sleep(f64::INFINITY);
    clock.sleep(1e300);
    drop(net::create_connection("127.0.0.1", 1, 1e300));
    drop(net::create_connection("127.0.0.1", 1, f64::NAN));
}

#[test]
fn home_mqtt_rejects_oversize_string_and_ring_presses_rejects_wildcards() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            best_effort::note("read the stream", conn.read(&mut buf));
            best_effort::said(conn.write_all(&[0x20, 2, 0, 0]));
        }
    });
    let mut sub = Subscriber::connect("127.0.0.1", port, None, None, "vulpine-test").unwrap();
    let huge_topic = "a".repeat(70_000);
    assert!(sub.send_message(&huge_topic, b"x").is_err());

    let mut rng = SplitMix64(0xF111_4003);
    let bad_parts = ["+", "#", "a/b", "..", ".", "loc\n1", "loc\0"];
    for _ in 0..128 {
        let bad = *rng.pick(&bad_parts);
        let json = format!(
            r#"{{"location":"{}","cameras":{{"aabbccddeeff":{{"subject":"front-door"}}}}}}"#,
            bad.replace('\n', "\\n").replace('\0', "\\u0000")
        );
        let block = pyjson::loads(&str_of(&json)).unwrap();
        assert!(
            ring_snapshot::presses(&block, &[]).is_err(),
            "accepted unsafe ring location: {bad:?}"
        );
    }
}
