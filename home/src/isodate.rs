//! `iso_ms` over Python 3.9's C `datetime.fromisoformat` (the
//! fixed `YYYY-MM-DD`, any one separator character, `HH[:MM[:SS[.fff[fff]]]]`,
//! an optional `+HH:MM[:SS[.ffffff]]` offset strictly inside ±24 h) and the
//! epoch arithmetic of `datetime.timestamp()`, plus the UTC ISO stamps
//! `datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat()` writes.

use crate::pyjson::{is_digit, py_strip_cp, Value};

/// Days from 1970-01-01 to y-m-d (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `parse_digits(p, &var, n)` on a NUL-terminated byte string.
fn digits(b: &[u8], at: usize, n: usize) -> Option<i64> {
    let mut v = 0i64;
    for k in 0..n {
        let c = *b.get(at + k)?;
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + i64::from(c - b'0');
    }
    Some(v)
}

/// `parse_hh_mm_ss_ff`: (h, m, s, us) or the C return code `< 0` / `1`.
fn hh_mm_ss_ff(b: &[u8], start: usize, end: usize) -> Result<([i64; 3], i64, bool), ()> {
    let mut vals = [0i64; 3];
    let mut p = start;
    for slot in vals.iter_mut() {
        *slot = digits(b, p, 2).ok_or(())?;
        p += 2;
        let c = b.get(p).copied().unwrap_or(0);
        p += 1;
        if p >= end {
            return Ok((vals, 0, c != 0));
        } else if c == b':' {
            continue;
        } else if c == b'.' {
            break;
        } else {
            return Err(());
        }
    }
    // the C loop falls through to the fraction after a third ':' too
    let remains = end - p;
    if remains != 6 && remains != 3 {
        return Err(());
    }
    let mut us = digits(b, p, remains).ok_or(())?;
    p += remains;
    if remains == 3 {
        us *= 1000;
    }
    Ok((vals, us, b.get(p).copied().unwrap_or(0) != 0))
}

/// `datetime.fromisoformat(text)` as (epoch microseconds of the wall time,
/// the offset as (seconds, microseconds) when one was given), `None` for
/// its ValueError.
pub fn fromisoformat(text: &[u32]) -> Option<(i64, Option<(i64, i64)>)> {
    let s: String = text
        .iter()
        .map(|&c| char::from_u32(c))
        .collect::<Option<_>>()?;
    let b = s.as_bytes();
    let len = b.len();
    let year = digits(b, 0, 4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let month = digits(b, 5, 2)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let day = digits(b, 8, 2)?;
    let (mut h, mut mi, mut se, mut us) = (0, 0, 0, 0);
    let mut offset = None;
    if len > 10 {
        let skip = match b[10] {
            c if c & 0x80 == 0 => 11,
            c => match c & 0xF0 {
                0xE0 => 13,
                0xF0 => 14,
                _ => 12,
            },
        };
        if skip > len {
            return None;
        }
        let start = skip;
        let end = len;
        let mut tz = start;
        loop {
            let c = b.get(tz).copied().unwrap_or(0);
            if c == b'+' || c == b'-' {
                break;
            }
            tz += 1;
            if tz >= end {
                break;
            }
        }
        let (vals, frac, trailing) = hh_mm_ss_ff(b, start, tz).ok()?;
        [h, mi, se] = vals;
        us = frac;
        if tz >= end {
            if trailing {
                return None;
            }
        } else {
            let tzlen = end - tz;
            if tzlen != 6 && tzlen != 9 && tzlen != 16 {
                return None;
            }
            let sign = if b[tz] == b'-' { -1 } else { 1 };
            let (tv, tus, rest) = hh_mm_ss_ff(b, tz + 1, end).ok()?;
            if rest {
                return None;
            }
            let seconds = sign * (tv[0] * 3600 + tv[1] * 60 + tv[2]);
            let micros = sign * tus;
            if seconds != 0 || micros != 0 {
                let total = seconds * 1_000_000 + micros;
                if total.abs() >= 86_400 * 1_000_000 {
                    return None;
                }
            }
            offset = Some((seconds, micros));
        }
    }
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || h > 23
        || mi > 59
        || se > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let wall = ((days * 86_400 + h * 3600 + mi * 60 + se) * 1_000_000) + us;
    Some((wall, offset))
}

/// `iso_ms(value)`.
pub fn iso_ms(value: Option<&Value>) -> Option<i64> {
    let Some(Value::Str(raw)) = value else {
        return None;
    };
    if raw.is_empty() {
        return None;
    }
    let mut text: Vec<u32> = py_strip_cp(raw).to_vec();
    if text.last() == Some(&u32::from('Z')) {
        text.pop();
        text.extend("+00:00".chars().map(u32::from));
    }
    if let Some(dot) = text.iter().position(|&c| c == u32::from('.')) {
        let (head, tail) = (&text[..dot], &text[dot + 1..]);
        let n = tail.iter().take_while(|&&c| is_digit(c)).count();
        let mut rebuilt = head.to_vec();
        rebuilt.push(u32::from('.'));
        rebuilt.extend_from_slice(&tail[..n.min(6)]);
        rebuilt.extend_from_slice(&tail[n..]);
        text = rebuilt;
    }
    let (wall, offset) = fromisoformat(&text)?;
    let (osec, ous) = offset.unwrap_or((0, 0));
    let utc_us = wall - (osec * 1_000_000 + ous);
    // (self - epoch).total_seconds() * 1000, then int(): the division is
    // correctly rounded as int / int is; exact below 2**53 microseconds.
    let seconds = utc_us as f64 / 1e6;
    Some((seconds * 1000.0) as i64)
}

/// `datetime.fromtimestamp(t, tz=timezone.utc).isoformat()` with the
/// `+00:00` suffix written as `Z`, for `t` a float.
pub fn utc_stamp(t: f64) -> String {
    if !t.is_finite() {
        return "1970-01-01T00:00:00Z".to_string();
    }
    // _PyTime_ObjectToTimeval with ROUND_HALF_EVEN
    let mut int_part = t.trunc();
    let mut frac = ((t - int_part) * 1e6).round_ties_even();
    if frac >= 1e6 {
        frac -= 1e6;
        int_part += 1.0;
    } else if frac < 0.0 {
        frac += 1e6;
        int_part -= 1.0;
    }
    let secs = int_part as i64;
    let us = frac as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let base = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    );
    if us != 0 {
        format!("{base}.{us:06}Z")
    } else {
        format!("{base}Z")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyjson::str_of;

    fn ms(s: &str) -> Option<i64> {
        iso_ms(Some(&Value::Str(str_of(s))))
    }

    #[test]
    fn accepts_what_python_3_9_accepts() {
        assert_eq!(ms("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(
            ms("2026-10-06T08:00:00.123456789Z"),
            ms("2026-10-06T08:00:00.123456Z")
        );
        assert_eq!(ms("2026-10-06T08"), ms("2026-10-06T08:00:00"));
        assert_eq!(ms("2026-10-06\u{e9}08:00"), ms("2026-10-06T08:00"));
        assert_eq!(ms("2026-10-06T08:00:00-00:70"), ms("2026-10-06T09:10:00Z"));
        assert!(ms("2026-10-06T08:00:00+05:30:15.123456").is_some());
        for bad in [
            "2026-10-06T08:00:00.1234Z",
            "2026-10-06T08:00:00+0530",
            "2026-10-06T24:00",
            "2026-10-06X",
            "20261006",
            "2026-10-06T8",
            "2026-10-06T08:00:00+24:00",
            "2026-02-30",
            "0000-01-01",
        ] {
            assert_eq!(ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn stamps_round_like_fromtimestamp() {
        assert_eq!(utc_stamp(1_791_244_800.0), "2026-10-06T00:00:00Z");
        assert_eq!(utc_stamp(1_791_244_800.123), "2026-10-06T00:00:00.123000Z");
        assert_eq!(utc_stamp(0.0), "1970-01-01T00:00:00Z");
    }
}
