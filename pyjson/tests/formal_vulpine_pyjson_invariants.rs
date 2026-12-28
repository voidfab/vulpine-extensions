//! Randomized adversarial formal invariants for `vulpine-pyjson`.

use vulpine_pyjson::pyjson::Value;
use vulpine_pyjson::{provider, pyjson, unicode, unicode314};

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

    fn range(&mut self, lo: usize, hi: usize) -> usize {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() as usize % (hi - lo))
    }

    fn gen_str_cps(&mut self, max_len: usize) -> Vec<u32> {
        let len = self.range(0, max_len + 1);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let cp = match self.next_u64() % 10 {
                0 => self.next_u64() as u32 % 0x20,
                1 => u32::from('"'),
                2 => u32::from('\\'),
                3 => 0x00E9,
                4 => 0x1F98A,
                5 => 0x10FFFF,
                6 => 0x007F,
                _ => 0x20 + (self.next_u64() as u32 % 95),
            };
            out.push(cp);
        }
        out
    }

    fn gen_value(&mut self, depth: usize) -> Value {
        let tag = if depth == 0 {
            self.next_u64() % 5
        } else {
            self.next_u64() % 7
        };
        match tag {
            0 => Value::Null,
            1 => Value::Bool(self.next_u64().is_multiple_of(2)),
            2 => {
                let s = match self.next_u64() % 6 {
                    0 => "0".to_string(),
                    1 => i64::MIN.to_string(),
                    2 => i64::MAX.to_string(),
                    3 => u64::MAX.to_string(),
                    4 => format!("-{}", u64::MAX),
                    _ => ((self.next_u64() as i64) % 1_000_000).to_string(),
                };
                Value::Int(s)
            }
            3 => {
                let x = match self.next_u64() % 10 {
                    0 => f64::NAN,
                    1 => f64::INFINITY,
                    2 => f64::NEG_INFINITY,
                    3 => -0.0,
                    4 => 0.0,
                    5 => 1e-5,
                    6 => 1e16,
                    7 => f64::MIN_POSITIVE,
                    8 => f64::MAX,
                    _ => ((self.next_u64() % 100_000) as f64) / 37.0 - 500.0,
                };
                Value::Float(x)
            }
            4 => Value::Str(self.gen_str_cps(12)),
            5 => {
                let n = self.range(0, 4);
                Value::List((0..n).map(|_| self.gen_value(depth - 1)).collect())
            }
            _ => {
                let n = self.range(0, 4);
                let mut d = Value::Dict(Vec::new());
                for _ in 0..n {
                    let k = self.gen_str_cps(6);
                    let v = self.gen_value(depth - 1);
                    d.set_cp(k, v);
                }
                d
            }
        }
    }
}

fn value_eq_nan(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => {
            (x.is_nan() && y.is_nan()) || (x.to_bits() == y.to_bits())
        }
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| value_eq_nan(p, q))
        }
        (Value::Dict(x), Value::Dict(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((k1, v1), (k2, v2))| k1 == k2 && value_eq_nan(v1, v2))
        }
        _ => false,
    }
}

#[test]
fn formal_depth_dos_protection_in_both_scanners() {
    // Iterative scanners handle deep nesting safely even on a small 512 KiB stack.
    let deep_arr = format!("{}{}", "[".repeat(4000), "]".repeat(4000));
    let deep_obj = format!("{}1{}", "{\"a\":".repeat(4000), "}".repeat(4000));
    let at_limit = format!("{}{}", "[".repeat(990), "]".repeat(990));
    let over_limit = format!("{}{}", "[".repeat(991), "]".repeat(991));

    let handle = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            assert!(provider::loads(deep_arr.as_bytes()).is_none());
            assert!(provider::loads(deep_obj.as_bytes()).is_none());

            let err = pyjson::loads_bytes(deep_arr.as_bytes()).unwrap_err();
            assert_eq!(err.0, "RecursionError");
            let err_obj = pyjson::loads_bytes(deep_obj.as_bytes()).unwrap_err();
            assert_eq!(err_obj.0, "RecursionError");
            assert_eq!(
                pyjson::loads_bytes(over_limit.as_bytes()).unwrap_err().0,
                "RecursionError"
            );

            let v = pyjson::loads_bytes(at_limit.as_bytes()).expect("990 depth succeeds");
            assert_eq!(pyjson::dumps(&v, None), at_limit);
            assert_eq!(pyjson::repr(&v), at_limit);
            assert_eq!(pyjson::repr_str(&[0x110000]), "'\\U00110000'");
        })
        .expect("spawn stack thread");
    handle.join().expect("recursion thread finished cleanly");
}

#[test]
fn formal_round_trip_determinism_and_nan_inf_handling() {
    let mut rng = SplitMix64::new(0x9100_0001);
    for _ in 0..512 {
        let v = rng.gen_value(3);
        let mut compact = String::new();
        pyjson::dump_compact(&mut compact, &v);
        let parsed = pyjson::loads(&pyjson::str_of(&compact)).expect("compact parses back");
        assert!(value_eq_nan(&v, &parsed), "mismatch on {compact}");
        let mut compact2 = String::new();
        pyjson::dump_compact(&mut compact2, &parsed);
        assert_eq!(compact, compact2, "compact dump must be deterministic");

        let pretty = pyjson::dumps(&v, Some(2));
        let parsed_pretty = pyjson::loads(&pyjson::str_of(&pretty)).expect("pretty parses back");
        assert!(value_eq_nan(&v, &parsed_pretty));

        let sorted_a = pyjson::dumps_cp(&v, None, true, true);
        let sorted_b = pyjson::dumps_cp(&v, None, true, true);
        assert_eq!(sorted_a, sorted_b);
    }
}

#[test]
fn formal_dump_overflow_and_out_of_range_codepoints() {
    // Regression: usize::MAX indent / level must not panic on multiplication/addition overflow.
    let nested = Value::List(vec![Value::Dict(vec![(
        pyjson::str_of("k"),
        Value::Int("1".into()),
    )])]);
    let mut out = String::new();
    pyjson::dump_indent(&mut out, &nested, usize::MAX);
    assert!(pyjson::loads(&pyjson::str_of(&out)).is_ok());

    let bounded = pyjson::dumps(&nested, Some(usize::MAX));
    assert!(pyjson::loads(&pyjson::str_of(&bounded)).is_ok());

    // Regression: invalid codepoints > 0x10FFFF in dump_str must still emit valid JSON.
    let mut rng = SplitMix64::new(0x9100_0002);
    for _ in 0..256 {
        let bad_cp = 0x110000 + (rng.next_u64() as u32 % 0x0100_0000);
        let v = Value::Str(vec![bad_cp, 0x1F98A, 0x41]);
        let dumped = pyjson::dumps(&v, None);
        let reparsed = pyjson::loads(&pyjson::str_of(&dumped)).expect("valid JSON");
        assert_eq!(reparsed, Value::Str(vec![0xFFFD, 0x1F98A, 0x41]));
    }
}

#[test]
fn formal_utf8_surrogateescape_and_provider_encoding_invariants() {
    let mut rng = SplitMix64::new(0x9100_0003);
    for _ in 0..512 {
        let len = rng.range(0, 64);
        let raw: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
        // surrogateescape decode -> encode is an exact identity on ALL byte slices!
        let cps = pyjson::decode_surrogateescape(&raw);
        let back = pyjson::encode_surrogateescape(&cps).expect("surrogateescape roundtrip");
        assert_eq!(back, raw);

        // strict UTF-8 agrees with std::str::from_utf8.
        let strict = pyjson::decode_utf8(&raw);
        assert_eq!(strict.is_ok(), std::str::from_utf8(&raw).is_ok());
        if let Ok(decoded) = strict {
            assert_eq!(pyjson::encode_utf8_strict(&decoded).unwrap(), raw);
        }

        // replace never panics and produces only valid scalar values.
        let rep = pyjson::decode_replace(&raw);
        assert!(rep.iter().all(|&c| char::from_u32(c).is_some()));

        // provider::decode_bytes never panics and outputs codepoints <= 0x10FFFF.
        if let Some(p_cps) = provider::decode_bytes(&raw) {
            assert!(p_cps.iter().all(|&c| c <= 0x10FFFF));
        }

        // Neither parser panics on arbitrary bytes.
        drop(pyjson::loads_bytes(&raw));
        drop(provider::loads(&raw));
        drop(pyjson::raw_decode(&cps));
    }
}

#[test]
fn formal_int_float_and_unicode_table_invariants() {
    let mut rng = SplitMix64::new(0x9100_0004);
    // Every range in unicode::DECIMAL and unicode314::DECIMAL is sorted and maps cleanly to 0..=9.
    for table in [unicode::DECIMAL, unicode314::DECIMAL] {
        for pair in table.windows(2) {
            assert!(pair[0].1 < pair[1].0);
        }
    }
    for &(lo, hi) in unicode::DECIMAL {
        assert!((hi - lo + 1).is_multiple_of(10));
        for c in lo..=hi {
            assert_eq!(pyjson::decimal_value(c), Some((c - lo) % 10));
        }
    }
    // i64/u64 edge bounds and 4300-digit cap in provider.
    for edge in [
        i64::MIN.to_string(),
        i64::MAX.to_string(),
        u64::MAX.to_string(),
        "-0".to_string(),
        "0000".to_string(),
    ] {
        let p = provider::py_int(&edge).expect("edge int parses");
        assert!(!p.is_empty());
        if edge == "-0" || edge == "0000" {
            assert_eq!(p, "0");
        }
    }
    assert!(provider::py_int(&"9".repeat(4300)).is_some());
    assert!(provider::py_int(&"9".repeat(4301)).is_none());
    assert!(provider::loads("9".repeat(4300).as_bytes()).is_some());
    assert!(provider::loads("9".repeat(4301).as_bytes()).is_none());

    let pool = b"0123456789+-_.eEinfNaN \t";
    for _ in 0..512 {
        let len = rng.range(0, 24);
        let s: String = (0..len)
            .map(|_| pool[rng.range(0, pool.len())] as char)
            .collect();
        let _ = pyjson::py_int(&pyjson::str_of(&s));
        let _ = provider::py_int(&s);
        let _ = provider::py_float(&s);
    }
}
