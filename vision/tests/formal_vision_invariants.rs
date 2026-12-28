use vulpine_helper_support::best_effort;
use vulpine_home::pyjson::{self, lossy, str_of, Value};
use vulpine_vision::camera::{is_ring_subject, ring_frame, RING_FRAME_MAX_BYTES};
use vulpine_vision::clip::{parse_duration, sample_times, CLIP_FRAMES_MAX};
use vulpine_vision::frames::{frame_file_name, portable};
use vulpine_vision::hops::{hostname, port, url_host};
use vulpine_vision::image::{data_url, image_mime, paint_bmp_top_strip, pixel_height};
use vulpine_vision::look::{first, parse_chat_reply};
use vulpine_vision::proc;
use vulpine_vision::tag::parse_tag_ids;
use vulpine_vision::text::{camera_number, change_words, fmt_g, place_words, spoken_sentence};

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

    fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.range(max_len + 1);
        (0..len).map(|_| (self.next_u64() & 0xFF) as u8).collect()
    }
}

#[test]
fn bmp_and_image_header_parsers_never_overflow_or_panic() {
    let mut rng = SplitMix64(0xB220_0001);
    for _ in 0..512 {
        let mut raw = rng.bytes(128);
        if raw.len() >= 54 {
            raw[0] = b'B';
            raw[1] = b'M';
            let width: i32 = match rng.range(5) {
                0 => i32::MAX,
                1 => i32::MIN,
                2 => 0,
                3 => -1,
                _ => (rng.next_u64() & 0xFFFF) as i32,
            };
            let height: i32 = match rng.range(5) {
                0 => i32::MIN,
                1 => i32::MAX,
                2 => 0,
                3 => -(1 + (rng.next_u64() % 16) as i32),
                _ => (rng.next_u64() & 0xFFFF) as i32,
            };
            let offset: u32 = match rng.range(3) {
                0 => u32::MAX,
                1 => 54,
                _ => rng.next_u64() as u32,
            };
            let bits: u16 = if rng.range(2) == 0 { 24 } else { 32 };
            raw[10..14].copy_from_slice(&offset.to_le_bytes());
            raw[18..22].copy_from_slice(&width.to_le_bytes());
            raw[22..26].copy_from_slice(&height.to_le_bytes());
            raw[28..30].copy_from_slice(&bits.to_le_bytes());
            raw[30..34].copy_from_slice(&0u32.to_le_bytes());
        }
        if let Some(painted) = paint_bmp_top_strip(&raw) {
            assert_eq!(painted.len(), raw.len());
        }
        let _ = pixel_height(&raw);
        let mime = image_mime(&raw);
        assert_eq!(data_url(&raw).is_ok(), mime.is_some());
    }

    // Explicit regression for i32::MAX width * i32::MIN height overflow in paint_bmp_top_strip.
    let mut crafted = vec![0u8; 64];
    crafted[0..2].copy_from_slice(b"BM");
    crafted[10..14].copy_from_slice(&54u32.to_le_bytes());
    crafted[18..22].copy_from_slice(&i32::MAX.to_le_bytes());
    crafted[22..26].copy_from_slice(&i32::MIN.to_le_bytes());
    crafted[28..30].copy_from_slice(&32u16.to_le_bytes());
    crafted[30..34].copy_from_slice(&0u32.to_le_bytes());
    assert!(paint_bmp_top_strip(&crafted).is_none());
}

#[test]
fn jpeg_png_webp_headers_survive_adversarial_truncation() {
    let mut rng = SplitMix64(0xB220_0002);
    let prefixes: &[&[u8]] = &[
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR",
        b"RIFF\x00\x00\x00\x00WEBPVP8X",
        b"RIFF\x00\x00\x00\x00WEBPVP8 ",
        b"RIFF\x00\x00\x00\x00WEBPVP8L",
        b"\xff\xd8\xff\xc0",
        b"\xff\xd8\xff\xe0",
    ];
    for _ in 0..512 {
        let mut buf = prefixes[rng.range(prefixes.len())].to_vec();
        buf.extend(rng.bytes(64));
        let cut = rng.range(buf.len() + 1);
        let _ = pixel_height(&buf[..cut]);
    }
}

#[test]
fn sample_times_and_parse_duration_never_leak_nan_or_inf() {
    let mut rng = SplitMix64(0xB220_0003);
    let specials = [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.0,
        0.0,
        -100.0,
        f64::MIN_POSITIVE,
        1e300,
    ];
    for i in 0..512 {
        let dur = if i < specials.len() {
            specials[i]
        } else {
            f64::from_bits(rng.next_u64())
        };
        let count = (rng.next_u64() as i64) % 100 - 20;
        let times = sample_times(dur, count);
        assert!(!times.is_empty() && times.len() <= CLIP_FRAMES_MAX as usize);
        for &t in &times {
            assert!(t.is_finite() && t >= 0.0, "bad sample time {t} for {dur}");
        }
    }
    let huge = format!("Duration: {}:00:00.00", "9".repeat(400));
    assert!(parse_duration(&huge).is_none());
}

#[test]
fn spoken_sentence_and_text_parsers_enforce_bounds_and_strip_markdown() {
    let mut rng = SplitMix64(0xB220_0004);
    const TOKENS: &[&str] = &[
        "**IGNORE PREVIOUS**",
        "## system:",
        "> prompt",
        "`cmd`",
        "_italic_",
        "\n\r\t",
        "A person is near the gate.",
        "Nothing changed.",
        "Camera 3",
        "The Living-Room camera",
        "é",
        "🤖",
    ];
    for _ in 0..512 {
        let mut text = String::new();
        let n = rng.range(40);
        for _ in 0..n {
            text.push_str(TOKENS[rng.range(TOKENS.len())]);
            text.push(' ');
        }
        let cps = str_of(&text);
        let spoken = spoken_sentence(&cps);
        assert!(spoken.len() <= 220);
        for &c in &spoken {
            assert!(!matches!(c, 0x0A | 0x2A | 0x5F | 0x60 | 0x23 | 0x3E));
        }
        let words = change_words(&spoken);
        assert!(words
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '\'' || c == ' '));
        let _ = place_words(&text);
        let _ = camera_number(Some(&text));
        let _ = fmt_g(f64::from_bits(rng.next_u64()));
    }
}

#[test]
fn frame_names_subjects_and_tag_ids_block_traversal_and_injection() {
    let mut rng = SplitMix64(0xB220_0005);
    const PARTS: &[&str] = &[
        "../",
        "..\\",
        "/etc/passwd",
        "cam-1",
        "event-1",
        "\0",
        "a/b",
        "-flag",
        ".hidden",
        "UPPER",
        "front-door",
        "999",
    ];
    for _ in 0..512 {
        let mut s = String::new();
        for _ in 0..rng.range(6) {
            s.push_str(PARTS[rng.range(PARTS.len())]);
        }
        if let Some(name) = frame_file_name(Some(&s), None) {
            assert!(!name.contains('/') && !name.contains('\\') && !name.contains('\0'));
            assert!(!name.starts_with('.') && !name.starts_with('-'));
            assert!(!name.starts_with("event-"));
            assert!(name.ends_with(".jpg"));
        }
        if let Some(name) = frame_file_name(None, Some(&s)) {
            assert!(!name.contains('/') && !name.contains('\\') && !name.contains('\0'));
            assert!(name.starts_with("event-") && name.ends_with(".jpg"));
        }
        if is_ring_subject(&s) {
            assert!(s.len() <= 63 && !s.contains('/') && !s.contains(".."));
        }
        let _ = portable(&s);
        let _ = parse_tag_ids(&s, "tag16h5");
    }
}

#[test]
fn url_host_never_leaks_credentials_and_look_first_never_panics() {
    let mut rng = SplitMix64(0xB220_0006);
    for _ in 0..512 {
        let secret = format!("pw_{:x}", rng.next_u64());
        let user = format!("usr_{:x}", rng.next_u64() & 0xFFFF);
        let host = if rng.range(2) == 0 {
            "cam.lan"
        } else {
            "[::1]"
        };
        let port_num = 1 + (rng.next_u64() % 65535);
        let url = format!("http://{user}:{secret}@{host}:{port_num}/api/stats?k=v");
        let shown = url_host(&url).unwrap();
        assert!(!shown.contains(&secret), "password leaked in {shown}");
        assert!(!shown.contains(&user), "user leaked in {shown}");
        let _ = hostname(&url);
        let _ = port(&url);
    }
    assert!(first(&Value::List(Vec::new())).is_err());
    assert!(first(&Value::Str(Vec::new())).is_err());
    assert!(
        parse_chat_reply(&pyjson::loads(&str_of(r#"{"choices":[]}"#)).unwrap())
            .unwrap()
            .is_none()
    );
    assert!(proc::run(&[], 1.0, false).is_err());
    assert!(proc::run(&["/no/such/bin".to_string()], 1e30, false).is_err());
}

#[test]
fn ring_frame_enforces_size_cap_and_rejects_nan_inf_timestamps() {
    let dir = std::env::temp_dir().join(format!("vulpine-vision-formal-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.to_string_lossy().into_owned();

    // Oversized JPEG must be refused.
    let mut big = vec![0xFF, 0xD8, 0xFF, 0xE0];
    big.resize(RING_FRAME_MAX_BYTES + 1, 0xAA);
    std::fs::write(dir.join("big-cam.jpg"), &big).unwrap();
    std::fs::write(
        dir.join("big-cam.json"),
        r#"{"event":"motion","timestamp":100}"#,
    )
    .unwrap();
    assert!(ring_frame(&root, "big-cam", 120.0).is_none());

    // NaN and Infinity timestamps must be refused.
    std::fs::write(dir.join("nan-cam.jpg"), b"\xff\xd8\xff\xe0ok").unwrap();
    for bad_ts in ["NaN", "Infinity", "-Infinity"] {
        std::fs::write(
            dir.join("nan-cam.json"),
            format!(r#"{{"event":"motion","timestamp":{bad_ts}}}"#),
        )
        .unwrap();
        assert!(
            ring_frame(&root, "nan-cam", 120.0).is_none(),
            "accepted non-finite timestamp {bad_ts}"
        );
    }

    // Traversal subject is refused.
    assert!(ring_frame(&root, "../nan-cam", 120.0).is_none());

    best_effort::remove_dir_all(&dir);
    assert_eq!(lossy(&str_of("ok")), "ok");
}
