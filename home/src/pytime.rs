//! The `datetime` arithmetic the Python original does, as CPython 3.9 computes it: aware datetimes as UTC
//! microseconds plus an offset, `astimezone()` into the host's zone (`localtime_r`, `TZ` honoured; a naive time
//! through CPython's `local_to_seconds`), `isoformat()` with and without `timespec="seconds"`,
//! `fromtimestamp(t, tz=utc)` (microseconds rounded half to even), `timestamp()`, the float `timedelta`
//! constructor, and the hermetic clock (`VULPINE_HOMECTL_FIXED_TIME_MS`).

use crate::isodate;
use crate::Crash;

const US: i64 = 1_000_000;
/// `utc_to_seconds(1970, 1, 1, 0, 0, 0)`: CPython counts seconds from 0001-01-01.
const EPOCH_S: i64 = 62_135_596_800;

/// An aware datetime: the instant in UTC microseconds and its UTC offset in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aware {
    pub us: i64,
    pub off: i64,
}

/// The host zone's offset at `t` (epoch seconds), `localtime_r`'s `tm_gmtoff`.
pub fn gmtoff(t: i64) -> Option<i64> {
    let tt = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r into a tm we own.
    let ok = unsafe { !libc::localtime_r(&tt, &mut tm).is_null() };
    ok.then_some(tm.tm_gmtoff)
}

/// `local(u)` of CPython's `local_to_seconds`, in CPython's seconds (from 0001-01-01).
fn local(u: i64) -> Option<i64> {
    let t = u - EPOCH_S;
    Some(u + gmtoff(t)?)
}

/// CPython 3.9's `local_to_seconds` for fold 0: the UTC seconds (from 0001-01-01) of a local wall time.
fn local_to_seconds(t: i64) -> Option<i64> {
    const MAX_FOLD: i64 = 24 * 3600;
    let lt = local(t)?;
    let a = lt - t;
    let u1 = t - a;
    let t1 = local(u1)?;
    let b = if t1 == t {
        let u2 = u1 - MAX_FOLD;
        let b2 = local(u2)? - u2;
        if a == b2 {
            return Some(u1);
        }
        b2
    } else {
        t1 - u1
    };
    let u2 = t - b;
    let t2 = local(u2)?;
    if t2 == t {
        return Some(u2);
    }
    if t1 == t {
        return Some(u1);
    }
    Some(u1.max(u2))
}

/// A naive wall time (epoch microseconds as if UTC) read as local time: its UTC microseconds.
pub fn naive_local_us(wall_us: i64) -> Option<i64> {
    let secs = wall_us.div_euclid(US);
    let micro = wall_us.rem_euclid(US);
    let u = local_to_seconds(secs + EPOCH_S)?;
    Some((u - EPOCH_S) * US + micro)
}

impl Aware {
    pub fn utc(us: i64) -> Aware {
        Aware { us, off: 0 }
    }

    /// `.astimezone()`: the same instant in the host's zone.
    pub fn local(self) -> Aware {
        let secs = self.us.div_euclid(US);
        Aware {
            us: self.us,
            off: gmtoff(secs).unwrap_or(0) * US,
        }
    }

    /// `.timestamp()`.
    pub fn timestamp(self) -> f64 {
        self.us as f64 / 1e6
    }

    /// The wall clock fields: (year, month, day, hour, minute, second, microsecond).
    pub fn fields(self) -> (i64, i64, i64, i64, i64, i64, i64) {
        let wall = self.us + self.off;
        let secs = wall.div_euclid(US);
        let micro = wall.rem_euclid(US);
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60, micro)
    }

    /// `.isoformat()` (`timespec="seconds"` when `seconds_only`).
    pub fn isoformat(self, seconds_only: bool) -> String {
        let (y, m, d, h, mi, s, micro) = self.fields();
        let mut out = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
        if !seconds_only && micro != 0 {
            out.push_str(&format!(".{micro:06}"));
        }
        let sign = if self.off < 0 { '-' } else { '+' };
        let off = self.off.abs();
        let (oh, om, os, ous) = (
            off / (3600 * US),
            off / (60 * US) % 60,
            off / US % 60,
            off % US,
        );
        out.push_str(&format!("{sign}{oh:02}:{om:02}"));
        if os != 0 || ous != 0 {
            out.push_str(&format!(":{os:02}"));
            if ous != 0 {
                out.push_str(&format!(".{ous:06}"));
            }
        }
        out
    }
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

/// `datetime.fromtimestamp(t, tz=timezone.utc)`: the microseconds rounded half to even.
pub fn from_timestamp(t: f64) -> Result<Aware, Crash> {
    if !t.is_finite() {
        return Err(Crash(if t.is_nan() {
            "ValueError: Invalid value NaN (not a number)".to_string()
        } else {
            "OverflowError: cannot convert float infinity to integer".to_string()
        }));
    }
    let mut int_part = t.trunc();
    let mut frac = ((t - int_part) * 1e6).round_ties_even();
    if frac >= 1e6 {
        frac -= 1e6;
        int_part += 1.0;
    } else if frac < 0.0 {
        frac += 1e6;
        int_part -= 1.0;
    }
    if int_part.abs() > 253_402_300_799.0 {
        return Err(Crash("ValueError: year is out of range".to_string()));
    }
    Ok(Aware::utc(int_part as i64 * US + frac as i64))
}

/// `datetime.fromisoformat(text)` → aware (the host's zone for a naive time when `local_naive`), or `None` for
/// the ValueError. A naive result with `local_naive` false is returned as its wall time with `off = i64::MIN`.
pub fn fromisoformat(text: &[u32]) -> Option<(i64, Option<i64>)> {
    let (wall, offset) = isodate::fromisoformat(text)?;
    Some((wall, offset.map(|(s, us)| s * US + us)))
}

/// `datetime.fromisoformat(text).timestamp()`: an aware time's instant, a naive one read as local time.
pub fn iso_timestamp(text: &[u32]) -> Option<f64> {
    let (wall, offset) = fromisoformat(text)?;
    let utc = match offset {
        Some(off) => wall - off,
        None => naive_local_us(wall)?,
    };
    Some(utc as f64 / 1e6)
}

/// `timedelta(**{unit: amount})` for a float `amount` in units of `factor` microseconds, as CPython's `accum`
/// rounds the leftover microseconds (half to even); `Err` is the OverflowError.
pub fn timedelta_us(amount: f64, factor: i64) -> Result<i64, Crash> {
    let int_part = amount.trunc();
    let frac = amount - int_part;
    let whole = (int_part as i128) * i128::from(factor);
    let leftover = frac * factor as f64;
    let leftover_int = leftover.trunc();
    let mut total = whole + leftover_int as i128;
    let rest = leftover - leftover_int;
    if rest != 0.0 {
        let mut rounded = rest.round();
        if (rounded - rest).abs() == 0.5 {
            // round half to even on the total
            let candidate = total + rounded as i128;
            if candidate % 2 != 0 {
                rounded -= rest.signum();
            }
        }
        total += rounded as i128;
    }
    let days = total.div_euclid(86_400 * i128::from(US));
    if days.abs() > 999_999_999 {
        return Err(Crash(format!(
            "OverflowError: days={days}; must have magnitude <= 999999999"
        )));
    }
    Ok(total as i64)
}

/// `aware - timedelta`, with the `date value out of range` OverflowError.
pub fn minus(a: Aware, delta_us: i64) -> Result<Aware, Crash> {
    let us = a.us - delta_us;
    let wall = us + a.off;
    // 0001-01-01 .. 9999-12-31T23:59:59.999999 as epoch microseconds
    if !(-62_135_596_800 * US..=253_402_300_799 * US + 999_999).contains(&wall) {
        return Err(Crash("OverflowError: date value out of range".to_string()));
    }
    Ok(Aware { us, off: a.off })
}

// ---------------------------------------------------------------- the clock

/// homectl's clock: the virtual one under `VULPINE_HOMECTL_FIXED_TIME_MS`, else the host's.
pub struct Clock {
    virtual_s: Option<f64>,
}

impl Clock {
    pub fn new(fixed_ms: Option<&str>) -> Result<Clock, Crash> {
        let virtual_s = match fixed_ms {
            None => None,
            Some(text) => {
                let digits = crate::pyjson::py_int(&crate::pyjson::str_of(text))
                    .ok_or_else(|| Crash(crate::pyjson::int_error(&crate::pyjson::str_of(text))))?;
                Some(digits.parse::<f64>().unwrap_or(f64::NAN) / 1000.0)
            }
        };
        Ok(Clock { virtual_s })
    }

    /// `_monotonic()`.
    pub fn monotonic(&self) -> f64 {
        if let Some(v) = self.virtual_s {
            return v;
        }
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime fills the timespec we own.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
    }

    /// `_sleep(seconds)`.
    pub fn sleep(&mut self, seconds: f64) {
        if let Some(v) = self.virtual_s.as_mut() {
            *v += seconds;
            return;
        }
        if seconds > 0.0 && seconds.is_finite() {
            if let Ok(d) = std::time::Duration::try_from_secs_f64(seconds) {
                std::thread::sleep(d);
            }
        }
    }

    /// `_utcnow()`.
    pub fn utcnow(&self) -> Result<Aware, Crash> {
        if let Some(v) = self.virtual_s {
            return from_timestamp(v);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Aware::utc(
            now.as_secs() as i64 * US + i64::from(now.subsec_micros()),
        ))
    }

    /// `time.time()` (the Ring frame store's clock).
    pub fn time(&self) -> f64 {
        if let Some(v) = self.virtual_s {
            return v;
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isoformat_writes_offsets_like_python() {
        let a = Aware {
            us: 1_791_244_800 * US,
            off: -7 * 3600 * US,
        };
        assert_eq!(a.isoformat(true), "2026-10-05T17:00:00-07:00");
        let b = Aware {
            us: 1_791_244_800 * US + 5,
            off: 0,
        };
        assert_eq!(b.isoformat(false), "2026-10-06T00:00:00.000005+00:00");
        assert_eq!(b.isoformat(true), "2026-10-06T00:00:00+00:00");
    }

    #[test]
    fn timedelta_rounds_the_leftover() {
        assert_eq!(timedelta_us(1.5, 3600 * US).unwrap(), 5_400 * US);
        assert_eq!(timedelta_us(90.0, 60 * US).unwrap(), 5_400 * US);
        assert!(timedelta_us(1e12, 86_400 * US).is_err());
    }
}
