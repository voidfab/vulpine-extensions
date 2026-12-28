//! The stdlib corners standup.py leans on beyond `json`, each the way `/usr/bin/python3` 3.9.6 does it on macOS:
//! `posixpath.realpath` (non-strict: a missing tail is kept, a symlink loop returns what was resolved plus the rest),
//! `abspath`, `normpath`, `join`, `split`, `basename`; `datetime` arithmetic for `--since` (`now - n * unit` with
//! timedelta's and date's range errors), `datetime.fromisoformat` (`isodate.rs`, the rules of 3.9's C
//! parser), `strftime("%Y-%m-%dT%H:%M:%SZ")`, `isoformat()`, `fromtimestamp(ms / 1000, tz=utc)`, float `//`; and the
//! `TimeoutExpired` text. Instants are UTC epoch microseconds.

use std::os::unix::ffi::{OsStrExt, OsStringExt};

use crate::courier::host;
use crate::courier::pyval;
use crate::pyjson;

#[allow(dead_code)]
#[path = "../../../home/src/isodate.rs"]
mod isodate;

// ---------------------------------------------------------------- posixpath

const SLASH: u32 = 0x2F;

fn cps(s: &str) -> Vec<u32> {
    pyjson::str_of(s)
}

/// `os.getcwd()` (str, surrogateescape).
fn getcwd() -> Vec<u32> {
    std::env::current_dir()
        .map(|d| host::surrogateescape(&d.into_os_string().into_vec()))
        .unwrap_or_default()
}

/// `posixpath.join(a, b)`.
pub fn join(a: &[u32], b: &[u32]) -> Vec<u32> {
    if b.first() == Some(&SLASH) {
        return b.to_vec();
    }
    let mut out = a.to_vec();
    if !(out.is_empty() || out.last() == Some(&SLASH)) {
        out.push(SLASH);
    }
    out.extend_from_slice(b);
    out
}

/// `posixpath.split(p)`.
fn split(p: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let i = p.iter().rposition(|&c| c == SLASH).map_or(0, |k| k + 1);
    let (head, tail) = (&p[..i], &p[i..]);
    let all_slashes = head.iter().all(|&c| c == SLASH);
    let head = if !head.is_empty() && !all_slashes {
        let end = head.iter().rposition(|&c| c != SLASH).map_or(0, |k| k + 1);
        &head[..end]
    } else {
        head
    };
    (head.to_vec(), tail.to_vec())
}

/// `os.path.basename(p.rstrip("/"))`.
pub fn name_of(p: &[u32]) -> Vec<u32> {
    let end = p.iter().rposition(|&c| c != SLASH).map_or(0, |k| k + 1);
    let p = &p[..end];
    let i = p.iter().rposition(|&c| c == SLASH).map_or(0, |k| k + 1);
    p[i..].to_vec()
}

/// `posixpath.normpath(p)`.
fn normpath(p: &[u32]) -> Vec<u32> {
    if p.is_empty() {
        return cps(".");
    }
    let mut initial = usize::from(p[0] == SLASH);
    if p.starts_with(&[SLASH, SLASH]) && !p.starts_with(&[SLASH, SLASH, SLASH]) {
        initial = 2;
    }
    let dot = cps(".");
    let dotdot = cps("..");
    let mut comps: Vec<&[u32]> = Vec::new();
    for comp in p.split(|&c| c == SLASH) {
        if comp.is_empty() || comp == dot.as_slice() {
            continue;
        }
        if comp != dotdot.as_slice()
            || (initial == 0 && comps.is_empty())
            || comps.last().is_some_and(|l| *l == dotdot.as_slice())
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = vec![SLASH; initial];
    for (k, comp) in comps.iter().enumerate() {
        if k > 0 {
            out.push(SLASH);
        }
        out.extend_from_slice(comp);
    }
    if out.is_empty() {
        cps(".")
    } else {
        out
    }
}

/// `posixpath.abspath(p)` (also verify's relpath).
pub fn abspath(p: &[u32]) -> Vec<u32> {
    if p.first() == Some(&SLASH) {
        normpath(p)
    } else {
        normpath(&join(&getcwd(), p))
    }
}

/// `os.path.islink(p)`: false on any error, an embedded NUL included.
fn islink(p: &[u32]) -> bool {
    let os = host::to_os(p);
    if os.as_bytes().contains(&0) {
        return false;
    }
    std::fs::symlink_metadata(&os).is_ok_and(|m| m.file_type().is_symlink())
}

fn readlink(p: &[u32]) -> Vec<u32> {
    std::fs::read_link(host::to_os(p))
        .map(|t| host::surrogateescape(&t.into_os_string().into_vec()))
        .unwrap_or_default()
}

type Seen = Vec<(Vec<u32>, Option<Vec<u32>>)>;

/// `posixpath._joinrealpath(path, rest, seen)`.
fn join_real(path: Vec<u32>, rest: &[u32], seen: &mut Seen) -> (Vec<u32>, bool) {
    let mut path = path;
    let mut rest = rest.to_vec();
    if rest.first() == Some(&SLASH) {
        rest.remove(0);
        path = vec![SLASH];
    }
    let dot = cps(".");
    let dotdot = cps("..");
    while !rest.is_empty() {
        let (name, tail) = match rest.iter().position(|&c| c == SLASH) {
            Some(k) => (rest[..k].to_vec(), rest[k + 1..].to_vec()),
            None => (rest.clone(), Vec::new()),
        };
        rest = tail;
        if name.is_empty() || name == dot {
            continue;
        }
        if name == dotdot {
            if path.is_empty() {
                path = dotdot.clone();
            } else {
                let (head, last) = split(&path);
                path = if last == dotdot {
                    join(&join(&head, &dotdot), &dotdot)
                } else {
                    head
                };
            }
            continue;
        }
        let newpath = join(&path, &name);
        if !islink(&newpath) {
            path = newpath;
            continue;
        }
        if let Some((_, cached)) = seen.iter().find(|(k, _)| *k == newpath) {
            match cached {
                Some(resolved) => {
                    path = resolved.clone();
                    continue;
                }
                None => return (join(&newpath, &rest), false),
            }
        }
        seen.push((newpath.clone(), None));
        let (resolved, ok) = join_real(path, &readlink(&newpath), seen);
        if !ok {
            return (join(&resolved, &rest), false);
        }
        if let Some(entry) = seen.iter_mut().find(|(k, _)| *k == newpath) {
            entry.1 = Some(resolved.clone());
        }
        path = resolved;
    }
    (path, true)
}

/// `os.path.realpath(p)` for a `str`.
pub fn realpath(p: &[u32]) -> Vec<u32> {
    let (path, _) = join_real(Vec::new(), p, &mut Vec::new());
    abspath(&path)
}

/// `os.path.isdir` / `os.path.isfile` of `p`: (is a folder, is a regular file), following symlinks.
pub fn kind(p: &[u32]) -> (bool, bool) {
    let os = host::to_os(p);
    if os.as_bytes().contains(&0) {
        return (false, false);
    }
    std::fs::metadata(&os).map_or((false, false), |m| (m.is_dir(), m.is_file()))
}

// ---------------------------------------------------------------- datetime

const US_PER_DAY: i128 = 86_400_000_000;
/// date.min and the end of date.max as epoch microseconds (0001-01-01, 10000-01-01).
const MIN_US: i128 = -62_135_596_800_000_000;
const END_US: i128 = 253_402_300_800_000_000;

/// `datetime.fromtimestamp(ms / 1000, tz=timezone.utc)` as epoch microseconds (ROUND_HALF_EVEN of the float).
pub fn from_ms(ms: i64) -> i128 {
    let t = ms as f64 / 1000.0;
    let mut whole = t.trunc();
    let mut frac = ((t - whole) * 1e6).round_ties_even();
    if frac >= 1e6 {
        frac -= 1e6;
        whole += 1.0;
    } else if frac < 0.0 {
        frac += 1e6;
        whole -= 1.0;
    }
    (whole as i128) * 1_000_000 + frac as i128
}

/// `datetime.now(timezone.utc)`.
pub fn wall_now() -> i128 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i128::try_from(d.as_micros()).unwrap_or(0)
}

/// `now - n * timedelta(<unit>=1)`: the instant, or the `OverflowError` line.
pub fn minus_units(now: i128, digits: &str, unit: u32) -> Result<i128, String> {
    let unit_us: i128 = match char::from_u32(unit) {
        Some('h') => 3_600_000_000,
        Some('d') => US_PER_DAY,
        _ => 7 * US_PER_DAY,
    };
    let c_int = || "OverflowError: Python int too large to convert to C int".to_string();
    let n: i128 = digits.parse().map_err(|_unparsed| c_int())?;
    let us = n.checked_mul(unit_us).ok_or_else(c_int)?;
    let days = us.div_euclid(US_PER_DAY);
    if days > i128::from(i32::MAX) {
        return Err(c_int());
    }
    if days > 999_999_999 {
        return Err(format!(
            "OverflowError: days={days}; must have magnitude <= 999999999"
        ));
    }
    let at = now - us;
    if at < MIN_US {
        return Err("OverflowError: date value out of range".to_string());
    }
    Ok(at)
}

/// `datetime.fromisoformat(text)` as (UTC instant, whether it was aware); `None` for the `ValueError`.
pub fn fromisoformat(text: &[u32]) -> Option<(i128, bool)> {
    let (wall, offset) = isodate::fromisoformat(text)?;
    let (osec, ous) = offset.unwrap_or((0, 0));
    Some((
        i128::from(wall) - i128::from(osec * 1_000_000 + ous),
        offset.is_some(),
    ))
}

/// `dt.astimezone(timezone.utc)`'s range check: the `OverflowError` line when the UTC date leaves 1..=9999.
pub fn in_range(at: i128) -> Result<i128, String> {
    if (MIN_US..END_US).contains(&at) {
        Ok(at)
    } else {
        Err("OverflowError: date value out of range".to_string())
    }
}

fn civil(at: i128) -> (i64, i64, i64, i64, i64, i64, i64) {
    let days = at.div_euclid(US_PER_DAY);
    let rem = at.rem_euclid(US_PER_DAY);
    let z = i64::try_from(days).unwrap_or(0) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let secs = i64::try_from(rem / 1_000_000).unwrap_or(0);
    let us = i64::try_from(rem % 1_000_000).unwrap_or(0);
    (y, m, d, secs / 3600, secs % 3600 / 60, secs % 60, us)
}

/// `dt.strftime("%Y-%m-%dT%H:%M:%SZ")` of a UTC instant (macOS pads the year to four digits).
pub fn strftime_z(at: i128) -> String {
    let (y, m, d, h, mi, s, _) = civil(at);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// `dt.isoformat()` of a UTC-aware instant.
pub fn isoformat_utc(at: i128) -> String {
    let (y, m, d, h, mi, s, us) = civil(at);
    let base = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
    if us == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{us:06}+00:00")
    }
}

/// `int(td.total_seconds() // 86400)` for a timedelta of `us` microseconds (float true division, then float `//`).
pub fn whole_days(us: i128) -> i64 {
    let vx = us as f64 / 1e6;
    let wx = 86_400.0_f64;
    let mut m = vx % wx;
    let mut div = (vx - m) / wx;
    if m != 0.0 {
        if (wx < 0.0) != (m < 0.0) {
            m += wx;
            div -= 1.0;
        }
    } else {
        m = 0.0_f64.copysign(wx);
    }
    let _ = m;
    let floordiv = if div != 0.0 {
        let f = div.floor();
        if div - f > 0.5 {
            f + 1.0
        } else {
            f
        }
    } else {
        0.0_f64.copysign(vx / wx)
    };
    floordiv as i64
}

/// `str(subprocess.TimeoutExpired(cmd, timeout))`.
pub fn timeout_text(argv: &[Vec<u32>], timeout: &str) -> String {
    let parts: Vec<String> = argv.iter().map(|a| pyval::repr_cps(a)).collect();
    format!(
        "Command '[{}]' timed out after {timeout} seconds",
        parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(p: &str) -> Vec<u32> {
        cps(p)
    }

    #[test]
    fn normpath_and_split_follow_posixpath() {
        assert_eq!(normpath(&s("//a//b/./../c/")), s("//a/c"));
        assert_eq!(normpath(&s("///a/..")), s("/"));
        assert_eq!(normpath(&s("../x/..")), s(".."));
        assert_eq!(normpath(&s("")), s("."));
        assert_eq!(split(&s("/a/b//")), (s("/a/b"), s("")));
        assert_eq!(split(&s("//x")), (s("//"), s("x")));
        assert_eq!(name_of(&s("/wb/ITEM-1-x///")), s("ITEM-1-x"));
        assert_eq!(join(&s("a/"), &s("b")), s("a/b"));
        assert_eq!(join(&s("a"), &s("/b")), s("/b"));
    }

    #[test]
    fn dates_print_like_python() {
        let now = from_ms(1_793_613_600_000);
        assert_eq!(isoformat_utc(now), "2026-11-02T10:00:00+00:00");
        assert_eq!(strftime_z(now), "2026-11-02T10:00:00Z");
        assert_eq!(
            isoformat_utc(from_ms(1_793_613_600_123)),
            "2026-11-02T10:00:00.123000+00:00"
        );
        assert_eq!(
            minus_units(now, "1", u32::from('w')).map(isoformat_utc),
            Ok("2026-10-26T10:00:00+00:00".into())
        );
        assert!(minus_units(now, "999999", u32::from('d')).is_err());
        assert_eq!(whole_days(-1), -1);
        assert_eq!(whole_days(86_400_000_000 * 15 + 5), 15);
    }
}
