use crate::ambience::player::ambience_target;
use crate::ambience::serve::parse_request;
use crate::ambience::sound::{self, Envelope, Generator, SOUNDS};
use crate::ambience::store::{valid_id, Book, Play, State as AmbState, HEARTBEAT_STALE_MS};
use crate::ambience::{self, ambience_volume, spoken_duration, spoken_room};
use crate::argparse::{self, Command};
use crate::byte_range::parse_range;
use crate::calibrate;
use crate::clip_volume::{self, ClipVolume, State as ClipState};
use crate::discover;
use crate::envelope;
use crate::pyjson::{self, str_of, Value};
use crate::render;
use crate::render_verb;
use crate::sonos_state;
use crate::speech_level;
use crate::{
    format_fill, pure_path, renderer_fetched, resolve_room, room_refusal, shlex_quote, splitlines,
    stem, upsample_2x, wav_info, xml_escape, xml_text, Fail,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % (bound as u64)).unwrap_or(0)
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next_usize(items.len())]
    }

    fn extreme_i64(&mut self) -> i64 {
        match self.next_usize(10) {
            0 => i64::MIN,
            1 => i64::MIN + 1,
            2 => i64::MAX,
            3 => i64::MAX - 1,
            4 => 0,
            5 => -1,
            6 => 100,
            7 => 101,
            8 => (self.next_u64() % 200) as i64 - 50,
            _ => self.next_u64() as i64,
        }
    }

    fn extreme_f64(&mut self) -> f64 {
        match self.next_usize(10) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => 0.0,
            4 => -0.0,
            5 => -12.5,
            6 => 999.4,
            7 => 1000.0,
            8 => 1e6,
            _ => ((self.next_u64() % 40_000) as f64 - 5_000.0) / 10.0,
        }
    }

    fn offset_i64(&mut self) -> i64 {
        (self.next_u64() % 101) as i64 - 50
    }

    fn opt_offset(&mut self) -> Option<i64> {
        self.next_bool().then(|| self.offset_i64())
    }

    fn adv_str(&mut self, max_len: usize) -> String {
        let frags: Vec<&str> = "|a|living-room|kitchen_1|garage_door|GARAGE-DOOR|everywhere|EVERYWHERE|../|..\\|/etc/passwd|#|+|+/room/#|\0|\r\n|\n|'|\"|`id`|$(uname)|;rm -rf|{room}|{{lit}}|<tag>&\"|\u{0661}\u{0662}\u{2028}🦊"
            .split('|')
            .collect();
        let mut out = String::new();
        for _ in 0..=self.next_usize(3) {
            out.push_str(frags[self.next_usize(frags.len())]);
            if out.len() >= max_len {
                break;
            }
        }
        out.chars().take(max_len).collect()
    }

    fn adv_value(&mut self, depth: usize) -> Value {
        let pick = self.next_usize(if depth == 0 { 5 } else { 7 });
        match pick {
            0 => Value::Null,
            1 => Value::Bool(self.next_bool()),
            2 => Value::int(self.extreme_i64()),
            3 => Value::Float(self.extreme_f64()),
            4 => Value::str(&self.adv_str(24)),
            5 => Value::List(
                (0..self.next_usize(4))
                    .map(|_| self.adv_value(depth - 1))
                    .collect(),
            ),
            _ => Value::Dict(
                (0..self.next_usize(4))
                    .map(|_| (str_of(&self.adv_str(16)), self.adv_value(depth - 1)))
                    .collect(),
            ),
        }
    }
}

fn s(text: &str) -> Value {
    Value::str(text)
}

fn dict(pairs: Vec<(&str, Value)>) -> Value {
    Value::Dict(pairs.into_iter().map(|(k, v)| (str_of(k), v)).collect())
}

// Family 1: Parsing, Routing, Exclusion, Path Confinement & Injection Refusal

#[test]
fn prop_resolve_room_and_refusal_never_panic_and_enforce_exclusions() {
    let mut rng = SplitMix64::new(0xF11A_0001);
    for _ in 0..320 {
        let excluded_field = *rng.choose(&["room", "entity", "notify", "label"]);
        let excluded_tok =
            *rng.choose(&["garage_door", "GARAGE_DOOR", "garage-door", "Garage-Door"]);
        let raw_name = rng.adv_str(32);

        let mut excl_target = dict(vec![("driver", s("ha"))]);
        let mut excl_room = "safe-room".to_string();
        match excluded_field {
            "room" => excl_room = format!("pre-{excluded_tok}-post"),
            key => crate::set(&mut excl_target, key, s(&format!("x-{excluded_tok}-y"))),
        }
        let mut grp_target = dict(vec![("driver", s("alexa"))]);
        if rng.next_bool() {
            crate::set(&mut grp_target, "group", Value::Bool(true));
        } else {
            crate::set(&mut grp_target, "label", s("All Everywhere Speakers"));
        }

        let rooms = dict(vec![
            (
                "aliases",
                dict(vec![
                    ("door-alias", s(&excl_room)),
                    ("all-alias", s("house-group")),
                    ("mqtt/#/+", s("office")),
                    ("bad-alias", rng.adv_value(1)),
                ]),
            ),
            (
                "targets",
                dict(vec![
                    (&excl_room, excl_target.clone()),
                    ("house-group", grp_target.clone()),
                    (
                        "office",
                        dict(vec![("driver", s("upnp")), ("host", s("127.0.0.1"))]),
                    ),
                    ("null-room", Value::Null),
                ]),
            ),
        ]);

        assert_eq!(
            room_refusal(&s(&excl_room), &excl_target).ok(),
            Some(Some("excluded"))
        );
        assert_eq!(
            room_refusal(&s("house-group"), &grp_target).ok(),
            Some(Some("group"))
        );

        for (alias, want) in [("door-alias", "excluded"), ("all-alias", "group")] {
            match resolve_room(&rooms, alias) {
                Err(Fail::Exit(json)) => {
                    let parsed = pyjson::loads(&str_of(&json)).expect("valid refusal json");
                    assert_eq!(parsed.get("ok"), Some(&Value::Bool(false)));
                    assert_eq!(parsed.get("refused"), Some(&s(want)));
                }
                Ok((r, _)) => panic!("{alias} resolved to {r:?}"),
                Err(Fail::Py(e)) => panic!("unexpected error: {}", e.named()),
            }
        }

        match resolve_room(&rooms, &raw_name) {
            Ok((resolved, _)) => {
                let low = resolved.to_lowercase();
                assert!(!low.contains("garage_door") && !low.contains("garage-door"));
                assert!(!low.contains("everywhere"));
            }
            Err(Fail::Exit(json)) => {
                let parsed = pyjson::loads(&str_of(&json)).expect("valid exit json");
                assert_eq!(parsed.get("ok"), Some(&Value::Bool(false)));
            }
            Err(Fail::Py(_)) => {}
        }

        let malformed = rng.adv_value(2);
        drop(resolve_room(&malformed, &raw_name));
        drop(room_refusal(&rng.adv_value(1), &malformed));
    }
}

#[test]
fn prop_mood_of_strict_allowlist_and_injection_refusal() {
    let mut rng = SplitMix64::new(0xF11A_0002);
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789-_ABCDEFGHIJKLMNOPQRSTUVWXYZ/+.#\0\r\n ";
    for _ in 0..384 {
        let raw: String = if rng.next_bool() {
            rng.adv_str(48)
        } else {
            (0..rng.next_usize(44))
                .map(|_| alphabet[rng.next_usize(alphabet.len())] as char)
                .collect()
        };
        let mut receipt = dict(vec![]);
        let got = render::mood_of(Some(&raw), &mut receipt);
        let trimmed = raw.trim();
        let ok = !trimmed.is_empty()
            && trimmed.len() <= 32
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if ok {
            assert_eq!(got.as_deref(), Some(trimmed));
            assert_eq!(receipt.get("mood"), Some(&s(trimmed)));
            assert!(receipt.get("mood_ignored").is_none());
        } else {
            assert_eq!(got, None);
            assert!(receipt.get("mood").is_none());
            assert_eq!(receipt.get("mood_ignored").is_some(), !trimmed.is_empty());
        }
    }
}

#[test]
fn prop_ambience_book_path_traversal_and_id_confinement() {
    let mut rng = SplitMix64::new(0xF11A_0003);
    let base = std::env::temp_dir().join(format!("vulpine-room-{}", std::process::id()));
    let book = Book::new(&base.to_string_lossy());
    if base.exists() {
        std::fs::remove_dir_all(&base).expect("pre-clean");
    }

    for _ in 0..320 {
        let id = if rng.next_usize(3) == 0 {
            format!("amb-{:012x}", rng.next_u64() & 0xFFFF_FFFF_FFFF)
        } else {
            rng.adv_str(160)
        };
        let expected = !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        assert_eq!(valid_id(&id), expected, "id={id:?}");

        if expected {
            let stop_p = book.stop_path(&id).expect("valid stop path");
            assert_eq!(stop_p.parent(), Some(book.dir.as_path()));
        } else {
            assert!(book.stop_path(&id).is_none());
            assert!(book.read(&id).is_none());
            assert!(!book.stop_asked(&id));
            assert!(book.ask_stop(&id).is_err());
            assert!(book.write(&sample_play(&id, AmbState::Starting)).is_err());
        }
    }

    let valid = sample_play("amb-deadbeef0123", AmbState::Playing);
    book.write(&valid).expect("valid write");
    assert_eq!(book.read(&valid.id), Some(valid.clone()));
    book.ask_stop(&valid.id).expect("valid stop");
    assert!(book.stop_asked(&valid.id));
    std::fs::remove_dir_all(&base).expect("cleanup");
}

#[test]
fn prop_shlex_quote_format_fill_xml_and_path_totality() {
    let mut rng = SplitMix64::new(0xF11A_0004);
    let fill = vec![
        ("url", "http://127.0.0.1:8861/a.wav".to_string()),
        ("room", "office".to_string()),
        ("text", "hello".to_string()),
        ("wav", "clip.wav".to_string()),
        ("audible_ms", "1200".to_string()),
        ("volume", "25".to_string()),
    ];
    for _ in 0..320 {
        let raw = rng.adv_str(64);
        let quoted = shlex_quote(&raw);
        assert!(!quoted.is_empty());
        let safe = !raw.is_empty()
            && raw
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
        assert!(
            safe && quoted == raw || !safe && quoted.starts_with('\'') && quoted.ends_with('\'')
        );

        drop(format_fill(&raw, &fill));
        let _ = splitlines(&raw);
        assert!(!pure_path(&raw).is_empty());
        let _ = stem(&raw);

        let esc = xml_escape(&raw);
        assert!(!esc.contains('<') && !esc.contains('>') && !esc.contains('"'));
        let doc = format!("<root><item a=\"1\">{esc}</item></root>");
        assert_eq!(xml_text(&doc, "item").as_deref(), Some(esc.as_str()));
        let _ = xml_text(&raw, "serviceType");
        let _ = discover::rsplit_n(&raw, ':', 2);
    }
}

#[test]
fn prop_byte_range_and_http_request_totality_and_bounds() {
    let mut rng = SplitMix64::new(0xF11A_0005);
    for _ in 0..384 {
        let len: usize = match rng.next_usize(6) {
            0 => 0,
            1 => 1,
            2 => 44,
            3 => 1024,
            4 => usize::try_from(u32::MAX).unwrap_or(1_000_000),
            _ => rng.next_usize(65_536),
        };
        let header = match rng.next_usize(7) {
            0 => format!("bytes={}-{}", rng.extreme_i64(), rng.extreme_i64()),
            1 => format!("bytes={}-", rng.next_u64() % 2048),
            2 => format!("bytes=-{}", rng.next_u64() % 2048),
            3 => "bytes=9999999999999999999999999999999999999999999-".to_string(),
            4 => "bytes=0-9999999999999999999999999999999999999999999".to_string(),
            5 => format!("bytes={}", rng.adv_str(32)),
            _ => rng.adv_str(40),
        };
        let (start, end, status) = parse_range(&header, len);
        assert!(status == 200 || status == 206);
        if status == 206 {
            assert!(len > 0 && i128::from(start as u64) <= i128::from(end) && end < len as i64);
            let hi = usize::try_from(end + 1).unwrap_or(0).min(len);
            assert!(start.min(len) <= hi);
        } else {
            assert_eq!((start, end), (0, len as i64 - 1));
        }

        let head = if rng.next_bool() {
            format!(
                "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: {header}\r\n\r\n",
                rng.choose(&["GET", "HEAD", "POST", ""]),
                rng.adv_str(32)
            )
        } else {
            rng.adv_str(80)
        };
        if let Some(req) = parse_request(&head) {
            assert!(!req.method.contains(' ') && !req.path.contains(' '));
        }
    }
}

// Family 2: Volume, Calibration, Audio DSP, WAV & Ambience State Invariants

const CLIP_STATES: [Option<ClipState>; 4] = [
    None,
    Some(ClipState::Tv),
    Some(ClipState::Music),
    Some(ClipState::Idle),
];

#[test]
fn prop_clip_volume_bounds_precedence_and_overflow_freedom() {
    let mut rng = SplitMix64::new(0xF11A_0006);
    for _ in 0..512 {
        let max = (rng.next_u64() % 101) as i64;
        let clip = ClipVolume {
            base: rng.extreme_i64(),
            explicit: rng.next_bool(),
            quiet: rng.next_bool(),
            quiet_cap: rng.next_bool().then(|| rng.extreme_i64()),
            max,
            offset: rng.offset_i64(),
            offset_tv: rng.opt_offset(),
            offset_music: rng.opt_offset(),
            offset_idle: rng.opt_offset(),
        };
        let player = rng
            .next_bool()
            .then(|| (rng.extreme_i64(), rng.next_bool(), rng.next_bool()));
        let pick = clip.pick_in(player, *rng.choose(&CLIP_STATES));

        assert!((0..=100).contains(&pick.volume) && pick.volume <= clip.max);
        assert!(matches!(
            pick.source,
            "room" | "asked" | "player" | "quiet_hours" | "ceiling"
        ));
        if clip.explicit {
            assert_eq!(pick.offset, 0);
            assert_ne!(pick.source, "player");
        }
        if player.is_some_and(|(_, muted, fixed)| muted || fixed) {
            assert_ne!(pick.source, "player");
        }

        let target = dict(vec![
            ("volume", Value::int(25)),
            ("max_volume", Value::int(max)),
        ]);
        let ask_vol = rng.extreme_i64();
        let asked_res = clip_volume::asked("living-room", &target, Some(ask_vol), clip.quiet);
        if ask_vol > max {
            let err_val = asked_res.expect_err("must refuse over ceiling");
            assert_eq!(err_val.get("reason"), Some(&s("volume_ceiling")));
            assert_eq!(err_val.get("max_volume"), Some(&Value::int(max)));
        } else {
            assert!(asked_res.is_ok());
        }
    }
}

#[test]
fn prop_calibrate_levels_bounds_monotonicity_and_merge_idempotence() {
    let mut rng = SplitMix64::new(0xF11A_0007);
    for _ in 0..320 {
        let base = rng.extreme_i64();
        let max = match rng.next_usize(6) {
            0 => -10,
            1 => 0,
            2 => i64::MAX,
            3 => i64::MAX - 1,
            _ => (rng.next_u64() % 101) as i64,
        };
        let given = match rng.next_usize(4) {
            0 => None,
            1 => Some(format!(
                "{},{},{}",
                rng.next_u64() % 120,
                rng.next_u64() % 120,
                rng.next_u64() % 120
            )),
            2 => Some(rng.adv_str(32)),
            _ => Some(String::new()),
        };
        match calibrate::levels(base, max, given.as_deref()) {
            Ok(lvls) => {
                assert!(!lvls.is_empty() && max >= 0);
                assert!(lvls.iter().all(|l| (0..=max).contains(l)));
                assert!(lvls.windows(2).all(|w| w[0] != w[1]));
                if given.is_none() {
                    assert!(lvls.len() <= 4 && lvls.windows(2).all(|w| w[0] < w[1]));
                    assert_eq!(lvls.last(), Some(&max));
                }
            }
            Err(msg) => assert!(!msg.is_empty()),
        }

        let room = rng.adv_str(16);
        let key = calibrate::offset_key(*rng.choose(&CLIP_STATES));
        let offset = (rng.next_u64() % 101) as i64 - 50;
        let m1 = calibrate::merged(Some(rng.adv_value(1)), &room, &key, offset);
        let m2 = calibrate::merged(Some(m1.clone()), &room, &key, offset);
        assert_eq!(pyjson::dumps(&m1, None), pyjson::dumps(&m2, None));
    }
}

#[test]
fn prop_speech_level_ceiling_monotonicity_odd_symmetry_and_nan_safety() {
    let mut rng = SplitMix64::new(0xF11A_0008);
    let ceiling = 0.891_250_938_133_745_5_f64 * 32_768.0;
    for _ in 0..320 {
        let g_cfg = speech_level::gain_db(&dict(vec![("gain_db", rng.adv_value(0))]));
        assert!(g_cfg.is_finite() && (0.0..=12.0).contains(&g_cfg));

        let gain = rng.extreme_f64();
        let mut samples = vec![0i16, i16::MAX, i16::MIN];
        for _ in 0..rng.next_usize(24) {
            samples.push(rng.next_u64() as i16);
        }
        let pcm: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
        let out = speech_level::lifted(&pcm, gain);

        if !gain.is_finite() || gain <= 0.0 {
            assert_eq!(out, pcm);
        } else {
            assert_eq!(out.len(), pcm.len());
            let out_s: Vec<i16> = out
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            assert_eq!(out_s[0], 0);
            assert!(out_s.iter().all(|v| f64::from(v.unsigned_abs()) <= ceiling));
            let a = (rng.next_u64() % 32_767) as i16;
            let b = (rng.next_u64() % 32_767) as i16;
            let (lo, hi) = (a.min(b), a.max(b));
            let pair_pcm: Vec<u8> = [lo, hi, -lo].iter().flat_map(|v| v.to_le_bytes()).collect();
            let pair_out: Vec<i16> = speech_level::lifted(&pair_pcm, gain)
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            assert!(pair_out[0] <= pair_out[1] && pair_out[0] == -pair_out[2]);
        }

        let up = upsample_2x(&pcm);
        assert_eq!(up.len(), (pcm.len() / 2) * 4);
        let up_s: Vec<i16> = up
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        for (idx, &orig) in samples.iter().enumerate() {
            assert_eq!(up_s[2 * idx], orig);
            let next = samples.get(idx + 1).copied().unwrap_or(orig);
            assert!((orig.min(next)..=orig.max(next)).contains(&up_s[2 * idx + 1]));
        }
    }
}

#[test]
fn prop_wav_header_and_wav_info_roundtrip_and_bounds() {
    let mut rng = SplitMix64::new(0xF11A_0009);
    for _ in 0..320 {
        let data_len = rng.extreme_i64();
        let rate = rng.extreme_i64();
        let h = render::wav_header(data_len, rate);
        assert_eq!(h.len(), 44);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(&h[36..40], b"data");
        if data_len <= 0 {
            assert_eq!(u32::from_le_bytes([h[40], h[41], h[42], h[43]]), 0);
        }
        if rate <= 0 {
            assert_eq!(u32::from_le_bytes([h[24], h[25], h[26], h[27]]), 0);
        }

        let valid_rate = 8_000 + (rng.next_u64() % 88_000) as i64;
        let valid_len = (rng.next_usize(2048) * 2) as i64;
        let mut wav = render::wav_header(valid_len, valid_rate);
        wav.resize(44 + usize::try_from(valid_len).unwrap_or(0), 0);
        let (r, ch, dur) = wav_info(&wav).ok().expect("valid wav parses");
        assert_eq!((r, ch), (valid_rate, 1));
        assert!(dur.is_finite() && dur >= 0.0);

        let amb_h = sound::wav_header(rng.next_u64(), rng.next_u64() as u32);
        assert_eq!(
            (&amb_h[0..4], &amb_h[8..12]),
            (b"RIFF".as_slice(), b"WAVE".as_slice())
        );

        let garbage: Vec<u8> = (0..rng.next_usize(64))
            .map(|_| rng.next_u64() as u8)
            .collect();
        drop(wav_info(&garbage));
    }
}

#[test]
fn prop_ambience_envelope_generator_and_play_state_invariants() {
    let mut rng = SplitMix64::new(0xF11A_000A);
    let states = [
        AmbState::Starting,
        AmbState::Playing,
        AmbState::Stopping,
        AmbState::Stopped,
        AmbState::Finished,
        AmbState::Failed,
        AmbState::Interrupted,
        AmbState::Lost,
    ];
    for _ in 0..320 {
        let total = match rng.next_usize(5) {
            0 => 0,
            1 => u64::MAX,
            2 => u64::MAX - 5,
            _ => rng.next_u64() % 500_000,
        };
        let rate = match rng.next_usize(4) {
            0 => 0,
            1 => 8_000,
            2 => 48_000,
            _ => rng.next_u64() as u32,
        };
        let env = Envelope::new(total, rate, rng.next_u64() % 1000);
        assert!(env.fade_in <= total / 4 && env.fade_out <= total / 2);

        let stop = rng.next_bool().then(|| {
            let at = if rng.next_bool() {
                u64::MAX - 3
            } else {
                rng.next_u64() % 500_000
            };
            let len = if rng.next_bool() {
                100
            } else {
                rng.next_u64() % 50_000
            };
            (at, len)
        });
        let end = env.end(stop);
        assert!(end <= total && env.gain_at(end, stop) == 0.0);
        assert_eq!(env.gain_at(end.saturating_add(1), stop), 0.0);
        let sample_i = if rng.next_bool() {
            end.saturating_sub(1)
        } else {
            rng.next_u64()
        };
        let g = env.gain_at(sample_i, stop);
        assert!(g.is_finite() && (0.0..=1.0).contains(&g));

        let sname = if rng.next_usize(6) < 5 {
            SOUNDS[rng.next_usize(SOUNDS.len())].name
        } else {
            "unknown-sound"
        };
        let _ = sound::lookup(&rng.adv_str(24));
        let mut gen = Generator::new(sname, rate, rng.next_u64());
        let mut buf = [0i16; 16];
        let fill_start = if rng.next_bool() { u64::MAX - 4 } else { end };
        gen.fill(fill_start, &mut buf, &env, stop);
        if fill_start >= end {
            assert!(buf.iter().all(|&x| x == 0));
        }

        let st = *rng.choose(&states);
        let mut p = sample_play("amb-0123456789ab", st);
        p.rate = rate.max(1);
        p.volume = (rng.next_u64() % 101) as i64;
        assert_eq!(Play::from_value(&p.to_value()), Some(p.clone()));
        assert_eq!(AmbState::parse(st.as_str()), Some(st));

        let now = p.created_at_ms.saturating_add(rng.next_u64() % 100_000);
        if !st.active() {
            assert_eq!(p.observed_state(now, |_| false), st);
        } else {
            assert_eq!(p.observed_state(now, |_| false), AmbState::Lost);
            let stale = p
                .heartbeat_ms
                .unwrap_or(p.created_at_ms)
                .saturating_add(HEARTBEAT_STALE_MS + 1);
            assert_eq!(p.observed_state(stale, |_| true), AmbState::Lost);
        }
        let _ = p.remaining_s(rng.next_u64());
        assert!(!spoken_duration(rng.next_u64()).is_empty());
        assert!(spoken_room(&rng.adv_str(24)).starts_with("the "));

        let max_v = (rng.next_u64() % 101) as i64;
        let row = dict(vec![
            ("driver", s("upnp")),
            ("host", s("127.0.0.1")),
            ("max_volume", Value::int(max_v)),
            ("ambience_volume", Value::int(rng.extreme_i64())),
        ]);
        let tgt = ambience_target(&row).expect("upnp target");
        let picked = ambience_volume("office", &row, &tgt, None).expect("default vol");
        assert!((0..=max_v).contains(&picked));
    }
}

// Family 3: CLI Parsers, Envelope Contract & Wire Serialization Totality

#[test]
fn prop_cli_parsers_and_surface_split_totality() {
    let mut rng = SplitMix64::new(0xF11A_000B);
    let tokens: Vec<&str> = "init list probe discover pause resume speak play start stop status sounds serve -- -h --help -hh -h= --format --format=json --format=yaml --full-output --room --text --wav --voice --mood --out --volume --quiet --stream --no-stream --dry-run --force --alexa --settle-s --timeout --fetch-timeout --levels --gap-s --pick --state --minutes --fade-s --id json office 25 -5 nan inf 1e999 999999999999999999999999"
        .split_whitespace()
        .collect();
    for _ in 0..512 {
        let argc = rng.next_usize(12);
        let argv: Vec<String> = (0..argc)
            .map(|_| {
                if rng.next_usize(4) == 0 {
                    rng.adv_str(24)
                } else {
                    (*rng.choose(&tokens)).to_string()
                }
            })
            .collect();

        if let Ok((stripped, full)) = envelope::split_surface(&argv) {
            if let Some(pos) = argv.iter().position(|a| a == "--") {
                assert!(stripped.ends_with(&argv[pos..]));
            } else {
                assert!(!stripped.iter().any(|a| a == "--full-output"));
            }
            if !argv.iter().any(|a| a == "--full-output") {
                assert!(!full);
            }
            match argparse::parse(&stripped) {
                Ok(parsed) => match parsed.command {
                    Command::Speak => assert!(parsed.room.is_some() && parsed.text.is_some()),
                    Command::Play => assert!(parsed.room.is_some() && parsed.wav.is_some()),
                    Command::Probe | Command::Pause | Command::Resume => {
                        assert!(parsed.room.is_some())
                    }
                    Command::Init | Command::List | Command::Discover => {}
                },
                Err(exit) => assert!(matches!(exit.code, 0..=2)),
            }
        }

        drop(ambience::parse(&argv));
        drop(calibrate::parse(&argv));
        drop(render_verb::parse(&argv));
        let _ = envelope::command_word(&argv);
        let _ = argparse::py_float(&rng.adv_str(32));
    }
}

#[test]
fn prop_envelope_wire_contract_sonos_and_alexa_totality() {
    let mut rng = SplitMix64::new(0xF11A_000C);
    let cmds = [
        "init", "list", "probe", "discover", "pause", "resume", "speak", "play",
    ];
    for _ in 0..384 {
        let ms = rng.extreme_f64();
        let dur = envelope::duration(ms);
        assert!(!dur.contains("NaN") && !dur.contains("inf"));
        assert!(dur.ends_with("ms") || dur.ends_with('s'));

        let cmd = *rng.choose(&cmds);
        let exit = *rng.choose(&[0, 1, 2, 3, 4, -1]);
        let receipt = rng.adv_value(2);
        assert!(envelope::CODES.contains(&envelope::code_for(cmd, &receipt, exit)));

        check_envelope_shape(&envelope::wrap(cmd, &receipt, exit, ms));
        let exit_env = envelope::wrap_exit(cmd, &rng.adv_str(48), ms);
        check_envelope_shape(&exit_env);
        check_envelope_shape(&envelope::wrap_usage(cmd, &rng.adv_str(48), ms));
        check_envelope_shape(&envelope::wrap_crash(cmd, &rng.adv_str(48), ms));

        let reparsed =
            pyjson::loads(&str_of(&pyjson::dumps(&exit_env, None))).expect("json roundtrip");
        assert!(matches!(reparsed, Value::Dict(_)));

        let msg = rng.adv_value(2);
        let _ = clip_volume::player_volume(Some(&msg));
        let grp = sonos_state::group_of(&msg, &s("RINCON_1"));
        let _ = sonos_state::container_type(Some(&msg));
        let _ = sonos_state::read(grp.as_ref(), |_| Some(msg.clone()));
        drop(discover::alexa_candidates(&msg, &rng.adv_value(2), &[]));

        let row = crate::net::Row {
            method: (*rng.choose(&["GET", "HEAD", "POST"])).to_string(),
            path: "/tts/x.wav".to_string(),
            peer: (*rng.choose(&["127.0.0.1", "192.0.2.10"])).to_string(),
            ua: String::new(),
            range: None,
            status: *rng.choose(&[200, 206, 404, 410, 500]),
            bytes: None,
            stream: None,
            error: None,
            t_ms: 0.0,
        };
        assert_eq!(
            renderer_fetched(std::slice::from_ref(&row), "127.0.0.1"),
            row.method == "GET" && (200..300).contains(&row.status) && row.peer == "127.0.0.1"
        );
    }
}

fn check_envelope_shape(env: &Value) {
    let ok = match env.get("ok") {
        Some(Value::Bool(b)) => *b,
        other => panic!("envelope ok must be bool: {other:?}"),
    };
    let meta = env.get("meta").expect("meta present");
    assert!(matches!(meta.get("command"), Some(Value::Str(_))));
    let Some(Value::Str(d)) = meta.get("duration") else {
        panic!("duration must be str");
    };
    let txt = pyjson::lossy(d);
    assert!(!txt.contains("NaN") && !txt.contains("inf"));
    if !ok {
        let err = env.get("error").expect("error present");
        let Some(Value::Str(c)) = err.get("code") else {
            panic!("error.code must be str");
        };
        assert!(envelope::CODES.contains(&pyjson::lossy(c).as_str()));
        assert!(matches!(err.get("message"), Some(Value::Str(_))));
        assert!(matches!(err.get("retryable"), Some(Value::Bool(_))));
    }
}

fn sample_play(id: &str, state: AmbState) -> Play {
    Play {
        id: id.to_string(),
        room: "guest-bedroom".to_string(),
        sound: "rain".to_string(),
        driver: "upnp".to_string(),
        target: Value::Null,
        duration_ms: 60_000,
        fade_s: 10,
        volume: 20,
        rate: 48_000,
        created_at_ms: 1_000_000,
        started_at_ms: Some(1_001_000),
        ends_at_ms: Some(1_060_000),
        state,
        pid: Some(4242),
        heartbeat_ms: Some(1_000_000),
        settled_at_ms: None,
        error: None,
        stop_reason: None,
        handed_over: false,
    }
}

// Regression Tests for Bugs Caught & Fixed by Formal Verification

#[test]
fn reg_clip_volume_saturates_extreme_i64_offsets() {
    let hi = ClipVolume {
        base: i64::MAX,
        explicit: false,
        quiet: true,
        quiet_cap: None,
        max: 50,
        offset: 25,
        offset_tv: None,
        offset_music: None,
        offset_idle: None,
    };
    assert_eq!(hi.pick_in(Some((i64::MAX, false, false)), None).volume, 50);
    let lo = ClipVolume {
        base: i64::MIN,
        offset: -25,
        ..hi
    };
    assert_eq!(lo.pick_in(None, None).volume, 0);
}

#[test]
fn reg_calibrate_levels_negative_max_and_large_max_no_panic() {
    assert!(calibrate::levels(25, -1, None).is_err());
    let big = calibrate::levels(0, i64::MAX, None).expect("large max");
    assert_eq!((big.len(), big[0], big[3]), (4, 0, i64::MAX));
}

#[test]
fn reg_speech_level_non_finite_and_huge_gain_db_no_nan() {
    let pcm: Vec<u8> = [0i16, 4000, -4000]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(speech_level::lifted(&pcm, bad), pcm);
    }
    let huge: Vec<i16> = speech_level::lifted(&pcm, 10_000.0)
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    assert_eq!(huge[0], 0);
    assert!(huge[1] > 0 && huge[1] == -huge[2]);
}

#[test]
fn reg_envelope_duration_non_finite_no_nan_or_inf() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(envelope::duration(bad), "0ms");
    }
}

#[test]
fn reg_render_wav_header_negative_and_overflow_bounds() {
    let neg = render::wav_header(-10, -48_000);
    assert_eq!(u32::from_le_bytes([neg[40], neg[41], neg[42], neg[43]]), 0);
    assert_eq!(u32::from_le_bytes([neg[24], neg[25], neg[26], neg[27]]), 0);
    let big = render::wav_header(i64::MAX, i64::MAX);
    assert_eq!(
        u32::from_le_bytes([big[4], big[5], big[6], big[7]]),
        u32::MAX
    );
    assert_eq!(
        u32::from_le_bytes([big[28], big[29], big[30], big[31]]),
        u32::MAX
    );
}

#[test]
fn reg_ambience_sound_stop_overflow_fill_overflow_and_zero_rate() {
    let env = Envelope::new(u64::MAX, 48_000, 10);
    let g = env.gain_at(u64::MAX - 2, Some((u64::MAX - 5, 100)));
    assert!(g.is_finite() && (0.0..=1.0).contains(&g));
    let mut out = [0i16; 8];
    Generator::new("rain", 0, 42).fill(u64::MAX - 2, &mut out, &env, None);
    Generator::new("waves", 0, 42).fill(0, &mut out, &Envelope::new(100, 48_000, 0), None);
}

#[test]
fn reg_ambience_spoken_duration_u64_max_no_overflow() {
    assert!(spoken_duration(u64::MAX).contains("hours"));
}

#[test]
fn reg_ambience_book_rejects_path_traversal_and_zero_rate() {
    let base = std::env::temp_dir().join(format!("vulpine-room-reg-{}", std::process::id()));
    let book = Book::new(&base.to_string_lossy());
    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "/abs/path",
        "a/b",
        "a\\b",
        ".hidden",
        "x\0y",
    ] {
        assert!(!valid_id(bad) && book.stop_path(bad).is_none() && book.read(bad).is_none());
        assert!(book.ask_stop(bad).is_err());
    }
    let mut zero_rate = sample_play("amb-1234", AmbState::Playing).to_value();
    crate::set(&mut zero_rate, "rate", Value::int(0));
    assert_eq!(Play::from_value(&zero_rate).expect("parses").rate, 48_000);
}
