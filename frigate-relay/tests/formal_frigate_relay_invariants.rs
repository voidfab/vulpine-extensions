use std::os::unix::fs::PermissionsExt;

use vulpine_frigate_relay::{
    id_ok, key_bytes, kind_for, load_secret, loopback_url, new_secret, pure_path, review_body,
    sign, tag, Ctx, Relay, KIND_MAX,
};
use vulpine_helper_support::best_effort;
use vulpine_home::pyjson::{self, str_of, Value};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }

    fn ascii(&mut self, max_len: usize) -> String {
        const CHARS: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_:/@[]\\?#% \t\r\n!+='\"";
        let len = self.range(max_len + 1);
        (0..len)
            .map(|_| CHARS[self.range(CHARS.len())] as char)
            .collect()
    }
}

#[test]
fn loopback_url_blocks_ssrf_bracket_smuggling_and_non_http_schemes() {
    let mut rng = SplitMix64(0xC330_0001);
    let adversarial = [
        "http://evil.com[::1]:8796/hooks/frigate",
        "http://[::1]evil.com/hooks/frigate",
        "http://127.0.0.1@evil.example/hooks/frigate",
        "http://localhost:8796@evil.example/hooks/frigate",
        "http://127.0.0.1\\@evil.example/hooks/frigate",
        "https://127.0.0.1:8796/hooks/frigate",
        "https://localhost:8796/hooks/frigate",
        "https://[::1]:8796/hooks/frigate",
        "ftp://127.0.0.1/x",
        "file:///etc/passwd",
        "http://127.0.0.2:8796/",
        "http://0177.0.0.1:8796/",
        "http://2130706433:8796/",
        "http://[::ffff:127.0.0.1]:8796/",
        "http://169.254.169.254/latest/meta-data/",
        "http://192.0.2.1:8796/",
    ];
    for url in adversarial {
        assert_ne!(loopback_url(url).ok(), Some(true), "SSRF bypass on {url:?}");
    }

    for _ in 0..512 {
        let host = match rng.range(6) {
            0 => "evil.example",
            1 => "192.0.2.44",
            2 => "169.254.169.254",
            3 => "evil.com[::1]",
            4 => "[::1]evil.com",
            _ => "127.0.0.1\\@evil.com",
        };
        let scheme = match rng.range(4) {
            0 => "http",
            1 => "https",
            2 => "gopher",
            _ => "HTTP",
        };
        let port = rng.next_u64() % 65535;
        let url = format!("{scheme}://{host}:{port}/hooks/frigate");
        assert_ne!(
            loopback_url(&url).ok(),
            Some(true),
            "unexpected loopback match for {url:?}"
        );

        let fuzz = rng.ascii(64);
        let _ = loopback_url(&fuzz);
    }

    for ok in [
        "http://127.0.0.1:8796/hooks/frigate",
        "http://localhost:8796/hooks/frigate",
        "http://[::1]:8796/hooks/frigate",
        "HTTP://LOCALHOST/x",
        "http://[::1]/x",
    ] {
        assert!(loopback_url(ok).unwrap(), "rejected valid {ok}");
    }
}

#[test]
fn signing_and_secret_validation_hold_invariants() {
    let mut rng = SplitMix64(0xC330_0002);
    let valid_secret = str_of("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw");
    for _ in 0..512 {
        let id = format!("msg_{:016x}", rng.next_u64());
        let ts = rng.next_u64() as i64;
        let body = rng.ascii(96).into_bytes();
        let sig1 = sign(&valid_secret, &str_of(&id), ts, &body).unwrap();
        let sig2 = sign(&valid_secret, &str_of(&id), ts, &body).unwrap();
        assert_eq!(sig1, sig2);
        assert!(sig1.starts_with("v1,"));
        let sig_ts = sign(&valid_secret, &str_of(&id), ts.wrapping_add(1), &body).unwrap();
        assert_ne!(sig1, sig_ts);
        let mut flipped = body.clone();
        flipped.push(b'!');
        let sig_body = sign(&valid_secret, &str_of(&id), ts, &flipped).unwrap();
        assert_ne!(sig1, sig_body);

        // Short or non-base64 secrets are always rejected.
        let bad = rng.ascii(20);
        if let Ok(decoded) = key_bytes(&str_of(&bad)) {
            assert!(decoded.len() >= 16);
        }
    }
    assert!(key_bytes(&str_of("whsec_AAAA")).is_err());
    assert!(key_bytes(&str_of("whsec_éééééééééééééééééééééééé")).is_err());
}

#[test]
fn review_body_tag_kind_and_relay_handle_enforce_bounds_on_fuzz_inputs() {
    let mut rng = SplitMix64(0xC330_0003);
    for _ in 0..512 {
        let cam = rng.ascii(80);
        let t = tag(&str_of(&cam));
        assert!(t
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')));
        let objs: Vec<Vec<u32>> = (0..rng.range(24)).map(|_| str_of(&rng.ascii(30))).collect();
        let kind = kind_for(&objs, &str_of(&cam));
        assert!(kind.len() <= KIND_MAX);
        assert!(!kind.ends_with(['.', '_', '-']));

        let id = rng.ascii(140);
        if id_ok(&str_of(&id)) {
            let trimmed = id.strip_suffix('\n').unwrap_or(&id);
            assert!(!trimmed.is_empty() && trimmed.len() <= 128);
            assert!(!trimmed.contains('/'));
            assert!(!trimmed.contains(' '));
        }

        // Review body with >16 objects/zones/detections caps each list at 16.
        let big_list = Value::List((0..32).map(|i| Value::str(&format!("item-{i}"))).collect());
        let msg = Value::Dict(vec![
            (str_of("type"), Value::str("new")),
            (
                str_of("after"),
                Value::Dict(vec![
                    (str_of("id"), Value::str("rev-123")),
                    (str_of("camera"), Value::str("front")),
                    (str_of("severity"), Value::str("alert")),
                    (
                        str_of("data"),
                        Value::Dict(vec![
                            (str_of("objects"), big_list.clone()),
                            (str_of("zones"), big_list.clone()),
                            (str_of("detections"), big_list),
                        ]),
                    ),
                ]),
            ),
        ]);
        let (body, why) = review_body(&msg).unwrap();
        assert_eq!(why, "alert");
        let body = body.unwrap();
        for key in ["objects", "zones", "detections"] {
            let Some(Value::List(items)) = body.get(key) else {
                panic!("missing list {key}");
            };
            assert!(items.len() <= 16);
        }
    }

    // Relay::handle survives arbitrary invalid UTF-8 / malformed JSON without panicking.
    let mut ctx = Ctx::from_env().unwrap();
    let mut relay = Relay::new(
        "http://127.0.0.1:1/hooks/frigate",
        str_of("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"),
    );
    for _ in 0..256 {
        let len = rng.range(128);
        let raw: Vec<u8> = (0..len).map(|_| (rng.next_u64() & 0xFF) as u8).collect();
        let _ = relay.handle(&mut ctx, &raw);
    }
    // Non-finite / negative sleep never panics.
    ctx.sleep(f64::NAN);
    ctx.sleep(f64::INFINITY);
    ctx.sleep(-5.0);
    let _ = pyjson::loads(&str_of("{}"));
}

#[test]
fn env_secret_enforces_owner_only_and_never_leaks_secret_in_errors() {
    let dir = std::env::temp_dir().join(format!("vulpine-frigate-formal-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("relay.env");
    let path_str = path.to_string_lossy().into_owned();
    let res = new_secret(&path_str).unwrap();
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));
    let contents = std::fs::read_to_string(&path).unwrap();
    let secret_line = contents
        .lines()
        .find(|l| l.starts_with("VULPINE_WEBHOOK_FRIGATE_SECRET="))
        .unwrap();
    let secret_val = secret_line.split_once('=').unwrap().1;
    assert!(!format!("{res:?}").contains(secret_val));
    assert!(load_secret(&path_str).is_ok());

    // World-readable file must be rejected without leaking the secret value.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = load_secret(&path_str).unwrap_err();
    assert!(!err.msg.contains(secret_val));

    // pure_path never panics on adversarial slashes.
    let mut rng = SplitMix64(0xC330_0004);
    for _ in 0..256 {
        let p = rng.ascii(64);
        assert!(!pure_path(&p).is_empty());
    }
    best_effort::remove_dir_all(&dir);
}
