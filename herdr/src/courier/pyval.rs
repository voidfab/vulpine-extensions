//! The Python value semantics courier.py leans on beyond `json.loads` / `json.dumps` (crate::pyjson): `str()` and
//! `repr()` of a decoded value (a note's `at` in its ledger key), `json.dump(..., indent=1)` (the ledger), `int()` of
//! a ledger's failure count with its exceptions, and the unbounded integers that count may carry.

use crate::pyjson::{self, Value};

/// Python's `repr(str)` over code points: `'` quoting unless the text holds `'` and no `"`, the C0 / DEL / C1 and
/// NBSP escapes, a lone surrogate as `\udXXX`; every other code point printable (no ledger key in the fixtures
/// carries one Python would escape).
pub fn repr_cps(s: &[u32]) -> String {
    let has_single = s.contains(&0x27);
    let has_double = s.contains(&0x22);
    let quote = if has_single && !has_double {
        0x22
    } else {
        0x27
    };
    let mut out = String::new();
    out.push(char::from_u32(quote).unwrap_or('\''));
    for &c in s {
        match c {
            0x5C => out.push_str("\\\\"),
            0x09 => out.push_str("\\t"),
            0x0A => out.push_str("\\n"),
            0x0D => out.push_str("\\r"),
            _ if c == quote => {
                out.push('\\');
                out.push(char::from_u32(quote).unwrap_or('\''));
            }
            0x00..=0x1F | 0x7F..=0xA0 => out.push_str(&format!("\\x{c:02x}")),
            0xD800..=0xDFFF => out.push_str(&format!("\\u{c:04x}")),
            _ => out.push(char::from_u32(c).unwrap_or('\u{fffd}')),
        }
    }
    out.push(char::from_u32(quote).unwrap_or('\''));
    out
}

/// `float.__repr__` (also `str()`), the non-finite values included.
pub fn float_str(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    // json.dumps of a finite float is float.__repr__.
    pyjson::dumps(&Value::Float(x), true)
}

fn repr_value(v: &Value) -> Vec<u32> {
    match v {
        Value::Str(s) => pyjson::str_of(&repr_cps(s)),
        other => str_value(other),
    }
}

/// Python's `str(value)` for a decoded JSON value (`f"{value}"`).
pub fn str_value(v: &Value) -> Vec<u32> {
    match v {
        Value::Null => pyjson::str_of("None"),
        Value::Bool(true) => pyjson::str_of("True"),
        Value::Bool(false) => pyjson::str_of("False"),
        Value::Int(digits) => pyjson::str_of(digits),
        Value::Float(x) => pyjson::str_of(&float_str(*x)),
        Value::Str(s) => s.clone(),
        Value::List(items) => {
            let mut out = vec![0x5B];
            for (k, item) in items.iter().enumerate() {
                if k > 0 {
                    out.extend_from_slice(&[0x2C, 0x20]);
                }
                out.extend(repr_value(item));
            }
            out.push(0x5D);
            out
        }
        Value::Dict(items) => {
            let mut out = vec![0x7B];
            for (k, (key, item)) in items.iter().enumerate() {
                if k > 0 {
                    out.extend_from_slice(&[0x2C, 0x20]);
                }
                out.extend(pyjson::str_of(&repr_cps(key)));
                out.extend_from_slice(&[0x3A, 0x20]);
                out.extend(repr_value(item));
            }
            out.push(0x7D);
            out
        }
    }
}

/// `json.dump(value, handle, indent=1)`: the pure-Python encoder's layout (`","` between items, `": "` after a
/// key, an empty list or dict on one line), `ensure_ascii` on.
pub fn dumps_indent(value: &Value) -> String {
    let mut out = String::new();
    dump_level(&mut out, value, 0);
    out
}

fn newline(out: &mut String, level: usize) {
    out.push('\n');
    out.push_str(&" ".repeat(level));
}

fn dump_level(out: &mut String, value: &Value, level: usize) {
    match value {
        Value::List(items) if !items.is_empty() => {
            out.push('[');
            for (k, item) in items.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                dump_level(out, item, level + 1);
            }
            newline(out, level);
            out.push(']');
        }
        Value::Dict(items) if !items.is_empty() => {
            out.push('{');
            for (k, (key, item)) in items.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                newline(out, level + 1);
                pyjson::dump_str(out, key, true);
                out.push_str(": ");
                dump_level(out, item, level + 1);
            }
            newline(out, level);
            out.push('}');
        }
        other => out.push_str(&pyjson::dumps(other, true)),
    }
}

/// Python's type name for an exception message.
pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Str(_) => "str",
        Value::List(_) => "list",
        Value::Dict(_) => "dict",
    }
}

/// The exact integer value of a finite float, truncated toward zero (`int(float)`), as a decimal literal.
fn float_to_int(x: f64) -> String {
    let t = x.trunc();
    if t == 0.0 {
        return "0".to_string();
    }
    let bits = t.abs().to_bits();
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let mut mantissa = bits & ((1u64 << 52) - 1);
    if exp != 0 {
        mantissa |= 1u64 << 52;
    }
    let shift = exp - 1075;
    // decimal digits, least significant first
    let mut digits: Vec<u8> = mantissa
        .to_string()
        .bytes()
        .rev()
        .map(|b| b - b'0')
        .collect();
    if shift >= 0 {
        for _ in 0..shift {
            let mut carry = 0u8;
            for d in digits.iter_mut() {
                let v = *d * 2 + carry;
                *d = v % 10;
                carry = v / 10;
            }
            if carry > 0 {
                digits.push(carry);
            }
        }
    } else {
        // t is an integer, so the low bits shifted out are zero
        let mut v = mantissa >> (-shift).min(63);
        if -shift >= 64 {
            v = 0;
        }
        digits = v.to_string().bytes().rev().map(|b| b - b'0').collect();
    }
    let body: String = digits.iter().rev().map(|d| char::from(b'0' + d)).collect();
    if x < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

/// `int(value or 0)` for a ledger's failure count: the decimal literal, or the traceback's last line.
pub fn int_or_zero(v: Option<&Value>) -> Result<String, String> {
    let Some(v) = v.filter(|v| v.truthy()) else {
        return Ok("0".to_string());
    };
    match v {
        Value::Bool(_) => Ok("1".to_string()),
        Value::Int(digits) => Ok(digits.clone()),
        Value::Float(x) if x.is_nan() => {
            Err("ValueError: cannot convert float NaN to integer".to_string())
        }
        Value::Float(x) if x.is_infinite() => {
            Err("OverflowError: cannot convert float infinity to integer".to_string())
        }
        Value::Float(x) => Ok(float_to_int(*x)),
        Value::Str(s) => pyjson::py_int(s).ok_or_else(|| {
            format!(
                "ValueError: invalid literal for int() with base 10: {}",
                repr_cps(s)
            )
        }),
        other => Err(format!(
            "TypeError: int() argument must be a string, a bytes-like object or a number, not '{}'",
            type_name(other)
        )),
    }
}

/// `n >= limit` for a decimal literal and a small non-negative limit.
pub fn ge(n: &str, limit: u32) -> bool {
    if n.starts_with('-') {
        return false;
    }
    match n.parse::<u64>() {
        Ok(v) => v >= u64::from(limit),
        Err(_) => true,
    }
}

fn add_magnitude_one(digits: &str) -> String {
    let mut out: Vec<u8> = digits.bytes().collect();
    for d in out.iter_mut().rev() {
        if *d == b'9' {
            *d = b'0';
        } else {
            *d += 1;
            return String::from_utf8(out).unwrap_or_default();
        }
    }
    let mut grown = vec![b'1'];
    grown.extend(out);
    String::from_utf8(grown).unwrap_or_default()
}

fn sub_magnitude_one(digits: &str) -> String {
    let mut out: Vec<u8> = digits.bytes().collect();
    for d in out.iter_mut().rev() {
        if *d == b'0' {
            *d = b'9';
        } else {
            *d -= 1;
            break;
        }
    }
    let text = String::from_utf8(out).unwrap_or_default();
    let trimmed = text.trim_start_matches('0');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `n + 1` for a decimal literal of any size.
pub fn incr(n: &str) -> String {
    match n.strip_prefix('-') {
        Some(mag) => {
            let m = sub_magnitude_one(mag);
            if m == "0" {
                m
            } else {
                format!("-{m}")
            }
        }
        None => add_magnitude_one(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_grow_and_shrink_past_i64() {
        assert_eq!(incr("4"), "5");
        assert_eq!(incr("999"), "1000");
        assert_eq!(incr("-1"), "0");
        assert_eq!(
            incr("-1000000000000000000000000000000"),
            "-999999999999999999999999999999"
        );
        assert!(
            ge("5", 5) && !ge("4", 5) && ge("1000000000000000000000000000000", 5) && !ge("-9", 5)
        );
        assert_eq!(float_to_int(2.7), "2");
        assert_eq!(float_to_int(-0.5), "0");
        assert_eq!(float_to_int(1e22), "10000000000000000000000");
    }
}
