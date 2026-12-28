//! The ambience pieces that need no player (the fake-player runs are tests/ambience.rs).

use super::player::ambience_target;
use super::serve::parse_request;
use super::sound::{lookup, wav_header, Envelope, Generator, SOUNDS};
use super::store::{Play, State, HEARTBEAT_STALE_MS};
use super::{
    ambience_fade_s, ambience_minutes, ambience_preset, ambience_volume, parse, spoken_duration,
    spoken_room, start_line, status_line, SLEEP_DEFAULT_MINUTES, SLEEP_FADE_S,
};
use crate::pyjson::{self, str_of, Value};
use vulpine_helper_support::best_effort;

fn play(state: State) -> Play {
    Play {
        id: "amb-0123456789ab".to_string(),
        room: "guest-bedroom".to_string(),
        sound: "rain".to_string(),
        driver: "upnp".to_string(),
        target: Value::Null,
        duration_ms: 40 * 60_000,
        fade_s: 30,
        volume: 20,
        rate: 48_000,
        created_at_ms: 1_000_000,
        started_at_ms: Some(1_001_000),
        ends_at_ms: Some(1_000_000 + 40 * 60_000),
        state,
        pid: Some(4242),
        heartbeat_ms: Some(1_000_000),
        settled_at_ms: None,
        error: None,
        stop_reason: None,
        handed_over: false,
    }
}

fn json(text: &str) -> Value {
    pyjson::loads(&str_of(text)).expect("test json")
}

#[test]
fn every_sound_names_its_source_and_license_and_the_aliases_resolve() {
    assert_eq!(SOUNDS.len(), 5);
    for sound in SOUNDS {
        assert!(sound.source.contains("synthesized"), "{}", sound.name);
        assert!(sound.license.contains("MIT"), "{}", sound.name);
        assert_eq!(lookup(sound.name).map(|s| s.name), Some(sound.name));
    }
    assert_eq!(lookup("Ocean").map(|s| s.name), Some("waves"));
    assert_eq!(lookup("brown noise").map(|s| s.name), Some("brown-noise"));
    assert_eq!(lookup(" RAIN ").map(|s| s.name), Some("rain"));
    assert_eq!(lookup("thunder"), None);
}

#[test]
fn the_envelope_fades_in_holds_and_fades_to_silence() {
    let env = Envelope::new(48_000 * 60, 48_000, 10);
    assert_eq!(env.fade_in, 48_000 * 3);
    assert_eq!(env.fade_out, 48_000 * 10);
    assert!(env.gain_at(0, None).abs() < 1e-9);
    assert!((env.gain_at(48_000 * 30, None) - 1.0).abs() < 1e-9);
    // half way through the fade-out: a quarter of the amplitude (quadratic)
    assert!((env.gain_at(48_000 * 55, None) - 0.25).abs() < 1e-6);
    assert!(env.gain_at(48_000 * 60 - 1, None) < 1e-6);
    assert_eq!(env.gain_at(48_000 * 60, None), 0.0);
    // a stop at 20 s fades over 3 s and ends the stream there
    let stop = Some((48_000 * 20, 48_000 * 3));
    assert_eq!(env.end(stop), 48_000 * 23);
    assert!((env.gain_at(48_000 * 20, stop) - 1.0).abs() < 1e-9);
    assert!(env.gain_at(48_000 * 23 - 1, stop) < 1e-6);
    assert_eq!(env.gain_at(48_000 * 23, stop), 0.0);
    // a fade longer than half the stream is held to half
    let short = Envelope::new(1_000, 100, 60);
    assert_eq!(short.fade_out, 500);
}

#[test]
fn the_wav_header_declares_the_whole_stream() {
    let h = wav_header(48_000 * 2, 48_000);
    assert_eq!(&h[0..4], b"RIFF");
    assert_eq!(&h[8..16], b"WAVEfmt ");
    assert_eq!(u32::from_le_bytes([h[24], h[25], h[26], h[27]]), 48_000);
    assert_eq!(u16::from_le_bytes([h[22], h[23]]), 1);
    assert_eq!(&h[36..40], b"data");
    assert_eq!(u32::from_le_bytes([h[40], h[41], h[42], h[43]]), 192_000);
    assert_eq!(u32::from_le_bytes([h[4], h[5], h[6], h[7]]), 192_036);
}

#[test]
fn every_sound_is_audible_unclipped_and_seeded() {
    let rate = 48_000u32;
    let n = 48_000 * 20;
    let env = Envelope::new(u64::MAX / 4, rate, 0);
    for sound in SOUNDS {
        let mut gen = Generator::new(sound.name, rate, 7);
        let mut pcm = vec![0i16; n];
        // past the fade-in
        gen.fill(48_000 * 10, &mut pcm, &env, None);
        let sum: f64 = pcm.iter().map(|x| f64::from(*x).powi(2)).sum();
        let rms = (sum / f64::from(u32::try_from(n).unwrap())).sqrt() / 32_768.0;
        let clipped = pcm.iter().filter(|x| x.unsigned_abs() >= 32_767).count();
        println!("{}: rms {rms:.4}, clipped {clipped}", sound.name);
        assert!(rms > 0.08 && rms < 0.2, "{} rms {rms}", sound.name);
        assert!(clipped * 1_000 < n, "{} clipped {clipped}", sound.name);
        let mut again = Generator::new(sound.name, rate, 7);
        let mut pcm2 = vec![0i16; n];
        again.fill(48_000 * 10, &mut pcm2, &env, None);
        assert_eq!(pcm, pcm2, "{} is seeded", sound.name);
    }
}

#[test]
fn the_stream_tail_is_silent() {
    let rate = 8_000u32;
    let total = 8_000 * 30;
    let env = Envelope::new(total, rate, 10);
    let mut gen = Generator::new("rain", rate, 1);
    let mut tail = vec![0i16; 800];
    gen.fill(total - 800, &mut tail, &env, None);
    let peak = tail.iter().map(|x| x.unsigned_abs()).max().unwrap();
    assert!(peak < 400, "peak {peak} in the last 0.1 s");
}

#[test]
fn spoken_lines_carry_rooms_sounds_and_durations_only() {
    assert_eq!(spoken_duration(45), "45 seconds");
    assert_eq!(spoken_duration(60), "1 minute");
    assert_eq!(spoken_duration(40 * 60), "40 minutes");
    assert_eq!(spoken_duration(90 * 60), "1 hour 30 minutes");
    assert_eq!(spoken_duration(120 * 60), "2 hours");
    assert_eq!(spoken_room("guest-bedroom"), "the guest bedroom");
    let p = play(State::Playing);
    assert_eq!(
        start_line(&p),
        "Rain in the guest bedroom for 40 minutes, fading out over the last 30 seconds."
    );
    let now = 1_000_000 + 17 * 60_000;
    assert_eq!(
        status_line(std::slice::from_ref(&p), None, now),
        "Rain in the guest bedroom: 23 minutes left."
    );
    let mut fading = play(State::Playing);
    fading.ends_at_ms = Some(now + 20_000);
    assert_eq!(
        status_line(&[fading], None, now),
        "Rain in the guest bedroom: fading out now."
    );
    let mut lost = play(State::Lost);
    lost.settled_at_ms = Some(now - 1_000);
    assert_eq!(
        status_line(&[], Some(&lost), now),
        "Nothing is playing. The rain in the guest bedroom stopped early: its timer was lost."
    );
    let mut done = play(State::Finished);
    done.settled_at_ms = Some(now - 1_000);
    assert_eq!(
        status_line(&[], Some(&done), now),
        "No ambience is playing."
    );
    for line in [
        start_line(&p),
        status_line(std::slice::from_ref(&p), None, now),
    ] {
        assert!(!line.contains("amb-"), "{line}");
    }
}

#[test]
fn the_record_round_trips_and_a_gone_process_reads_as_lost() {
    let p = play(State::Playing);
    let back = Play::from_value(&p.to_value()).expect("round trip");
    assert_eq!(back, p);
    let now = 1_000_000 + 1_000;
    assert_eq!(p.observed_state(now, |_| true), State::Playing);
    assert_eq!(p.observed_state(now, |_| false), State::Lost);
    let stale = 1_000_000 + HEARTBEAT_STALE_MS + 1;
    assert_eq!(p.observed_state(stale, |_| true), State::Lost);
    let settled = play(State::Finished);
    assert_eq!(settled.observed_state(stale, |_| false), State::Finished);
    assert_eq!(p.remaining_s(1_000_000 + 39 * 60_000 + 500), Some(60));
}

#[test]
fn a_sonos_room_plays_ambience_over_its_own_upnp_and_an_echo_cannot() {
    let sonos = json(
        r#"{"driver": "sonos_clip", "host": "192.0.2.71", "volume": 25, "stream": true, "label": "Guest bedroom"}"#,
    );
    let t = ambience_target(&sonos).expect("sonos plays");
    assert_eq!(
        pyjson::dumps(&t, None),
        r#"{"driver": "upnp", "host": "192.0.2.71", "volume": 25, "label": "Guest bedroom"}"#
    );
    let ha = json(r#"{"driver": "ha", "entity": "media_player.x", "mode": "announce"}"#);
    assert_eq!(ambience_target(&ha).expect("ha plays"), ha);
    let over = json(
        r#"{"driver": "sonos_clip", "host": "h", "ambience": {"driver": "ha", "entity": "media_player.y"}}"#,
    );
    assert_eq!(
        pyjson::dumps(&ambience_target(&over).expect("override"), None),
        r#"{"driver": "ha", "entity": "media_player.y"}"#
    );
    let echo = json(r#"{"driver": "alexa", "entity": "media_player.echo"}"#);
    assert!(ambience_target(&echo).is_err());
    let cli = json(r#"{"driver": "cli", "command": ["x"]}"#);
    assert!(ambience_target(&cli).is_err());
}

#[test]
fn the_options_parse_and_unknown_ones_refuse() {
    let argv: Vec<String> = [
        "start",
        "--room",
        "bedroom",
        "--sound=rain",
        "--minutes",
        "40",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let o = parse(&argv).expect("parses");
    assert_eq!(o.verb, "start");
    assert_eq!(o.room.as_deref(), Some("bedroom"));
    assert_eq!(o.sound.as_deref(), Some("rain"));
    assert_eq!(o.minutes.as_deref(), Some("40"));
    let bad: Vec<String> = ["stop", "--loud"].iter().map(ToString::to_string).collect();
    assert!(parse(&bad).is_err());
    let missing: Vec<String> = ["start", "--room"]
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(parse(&missing).is_err());
    assert!(parse(&[]).is_err());
}

#[test]
fn a_range_request_resumes_where_the_player_left_off() {
    let r = parse_request("GET /ambience/x.wav HTTP/1.1\r\nHost: h\r\nRange: bytes=1044-\r\n\r\n")
        .expect("parses");
    assert_eq!(r.method, "GET");
    assert_eq!(r.path, "/ambience/x.wav");
    assert_eq!(r.range_start, Some(1_044));
    let plain = parse_request("HEAD /a HTTP/1.1\r\n\r\n").expect("parses");
    assert_eq!(plain.range_start, None);
}

/// An ambience never sets a player over the room's ceiling: an asked volume over it is refused, a row
/// volume over it is clamped.
#[test]
fn the_ambience_volume_stays_under_the_rooms_max_volume() {
    let row =
        json(r#"{"driver": "sonos_clip", "host": "192.0.2.71", "volume": 25, "max_volume": 30}"#);
    let target = ambience_target(&row).expect("a sonos row");
    assert_eq!(
        ambience_volume("guest-bedroom", &row, &target, Some("30")),
        Ok(30)
    );
    let refused =
        ambience_volume("guest-bedroom", &row, &target, Some("45")).expect_err("over the ceiling");
    assert_eq!(
        refused.get("error").map(crate::py_str).as_deref(),
        Some("the guest bedroom speaker is capped at 30")
    );
    let loud = json(r#"{"driver": "upnp", "host": "192.0.2.71", "ambience_volume": 70}"#);
    assert_eq!(
        ambience_volume("office", &loud, &loud, None),
        Ok(50),
        "the default ceiling"
    );
    assert!(ambience_volume("office", &loud, &loud, Some("101")).is_err());
}

#[test]
fn per_room_defaults_sleep_preset_and_pause_shortening() {
    let bedroom = json(
        r#"{"driver": "sonos_clip", "host": "192.0.2.71", "ambience_minutes": 45, "ambience_volume": 18, "ambience_fade_s": 60}"#,
    );
    let target = ambience_target(&bedroom).expect("sonos target");
    assert_eq!(ambience_minutes(&bedroom, &target, None, None), Ok(45.0));
    assert_eq!(
        ambience_volume("guest-bedroom", &bedroom, &target, None),
        Ok(18)
    );
    assert_eq!(
        ambience_fade_s(&bedroom, &target, None, None, 45 * 60_000),
        Ok(60)
    );

    let preset = ambience_preset(&bedroom, &target, Some("sleep")).expect("sleep preset");
    assert_eq!(preset, Some("sleep"));
    assert_eq!(
        ambience_fade_s(&bedroom, &target, None, preset, 45 * 60_000),
        Ok(SLEEP_FADE_S)
    );
    let plain = json(r#"{"driver": "ha", "entity": "media_player.office"}"#);
    assert_eq!(
        ambience_minutes(&plain, &plain, None, Some("sleep")),
        Ok(SLEEP_DEFAULT_MINUTES)
    );
    assert!(ambience_preset(&plain, &plain, Some("nap")).is_err());

    // Pause-aware envelope shortening: 40 min with 10 min fade, paused 5 min at 10 min
    let rate = 100u32;
    let env = Envelope::new(2400 * u64::from(rate), rate, 600);
    let shortened = env.shorten_for_pause(600 * u64::from(rate), 300 * u64::from(rate));
    assert_eq!(shortened.total, 2100 * u64::from(rate));
    assert_eq!(shortened.fade_out, 600 * u64::from(rate));
    // Paused 15 min at 20 min -> 5 min left, fade starts smoothly at cursor without discontinuity
    let compressed = env.shorten_for_pause(1200 * u64::from(rate), 900 * u64::from(rate));
    assert_eq!(compressed.total, 1500 * u64::from(rate));
    assert_eq!(compressed.fade_out, 300 * u64::from(rate));
    assert!((compressed.gain_at(1200 * u64::from(rate), None) - 1.0).abs() < 1e-9);
    assert_eq!(compressed.gain_at(1500 * u64::from(rate), None), 0.0);
    // Stop after pause clamps stop fade to remaining on-time budget
    assert_eq!(
        env.stop_fade_len(
            2390 * u64::from(rate),
            8 * u64::from(rate),
            3 * u64::from(rate)
        ),
        2 * u64::from(rate)
    );
}

#[test]
fn room_range_sound_level_and_store_hardening_256_trials() {
    use super::sound;
    use super::store::Book;
    use crate::byte_range::parse_range;
    use crate::speech_level;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let mut state = 0xF64C_u64;
    let mut next = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    assert_eq!(parse_range("bytes=-", 100), (0, 99, 200));
    assert_eq!(parse_range("bytes=-10-20", 100), (0, 99, 200));
    assert_eq!(
        speech_level::lifted(&[0, 64, 0, 128], f64::NAN),
        vec![0, 64, 0, 128]
    );
    assert_eq!(
        speech_level::lifted(&[0, 64, 0, 128], f64::INFINITY),
        vec![0, 64, 0, 128]
    );
    for _ in 0..256 {
        let len = ((next() % 4096) + 1) as usize;
        let bad = format!("bytes=-{}-{}", next() % 50, next() % 50);
        assert_eq!(parse_range(&bad, len), (0, len as i64 - 1, 200));
        assert_eq!(sound::to_i16(f64::NAN), 0);
        assert_eq!(sound::to_i16(f64::INFINITY), 0);
        assert_eq!(sound::to_i16(f64::NEG_INFINITY), 0);
        let raw_vol = (next() as i64) % 500 - 200;
        let mut rec = play(State::Playing);
        rec.volume = raw_vol;
        let p = Play::from_value(&rec.to_value()).unwrap();
        assert!((0..=100).contains(&p.volume));
    }
    let dir = std::env::temp_dir().join(format!("store-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let book = Book::new(&dir.to_string_lossy());
    let sample = play(State::Playing);
    book.write(&sample).unwrap();
    assert_eq!(
        std::fs::metadata(book.dir.join(format!("{}.json", sample.id)))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let real = dir.join("secret.json");
    std::fs::write(&real, b"{}").unwrap();
    let link = book.dir.join("amb-sym000000001.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(book.read("amb-sym000000001").is_none());
    let fifo = book.stop_path("amb-fifo00000001").unwrap();
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is NUL-terminated and outlives the call.
    let made = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    assert_eq!(made, 0);
    assert!(!book.stop_asked("amb-fifo00000001"));
    best_effort::remove_dir_all(&dir);
}
