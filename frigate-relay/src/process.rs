//! The process: the clock (virtual in hermetic mode), the reconnect bound, and the JSON log line.

use super::*;
use vulpine_helper_support::best_effort;

/// The clock (virtual in hermetic mode) and the reconnect bound.
pub struct Ctx {
    pub(crate) virtual_s: Option<f64>,
    pub(crate) max_reconnects: i64,
}

pub(crate) fn env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// `int(text)` or the ValueError's traceback line.
pub(crate) fn py_int_i64(text: &str) -> Result<i64, Crash> {
    let cps = str_of(text);
    let digits = pyjson::py_int(&cps).ok_or_else(|| Crash(pyjson::int_error(&cps)))?;
    digits.parse::<i64>().map_err(|_too_large| {
        Crash("OverflowError: Python int too large to convert to C long".to_string())
    })
}

extern "C" {
    pub(crate) fn tzset();
}

impl Ctx {
    pub fn from_env() -> Result<Ctx, Crash> {
        let virtual_s = match env("VULPINE_FRIGATE_RELAY_FIXED_TIME_MS") {
            Some(ms) if !ms.is_empty() => Some(py_int_i64(&ms)? as f64 / 1000.0),
            _ => None,
        };
        let max_reconnects = match env("VULPINE_FRIGATE_RELAY_MAX_RECONNECTS") {
            Some(n) if !n.is_empty() => py_int_i64(&n)?,
            _ => 0,
        };
        Ok(Ctx {
            virtual_s,
            max_reconnects,
        })
    }

    pub fn now(&self) -> f64 {
        self.virtual_s.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        })
    }

    pub fn sleep(&mut self, seconds: f64) {
        if !seconds.is_finite() || seconds <= 0.0 {
            return;
        }
        match self.virtual_s.as_mut() {
            Some(t) => *t += seconds,
            None => {
                if let Ok(duration) = std::time::Duration::try_from_secs_f64(seconds) {
                    std::thread::sleep(duration);
                }
            }
        }
    }

    /// `time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(now))`.
    pub(crate) fn ts(&self) -> String {
        let t = self.now().floor() as libc::time_t;
        // SAFETY: tzset reads TZ; localtime_r fills the zeroed tm we own.
        let tm = unsafe {
            tzset();
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                let zero: libc::time_t = 0;
                libc::gmtime_r(&zero, &mut tm);
            }
            tm
        };
        let off = tm.tm_gmtoff;
        let sign = if off < 0 { '-' } else { '+' };
        let off = off.unsigned_abs();
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}{:02}",
            i64::from(tm.tm_year) + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            off / 3600,
            off % 3600 / 60
        )
    }

    /// `log(event, **fields)`: one JSON line, keys sorted, flushed.
    pub(crate) fn log(&self, event: &str, fields: Vec<(&str, Value)>) {
        let mut row = vec![
            (str_of("ts"), Value::str(&self.ts())),
            (str_of("event"), Value::str(event)),
        ];
        for (k, v) in fields {
            let key = str_of(k);
            match row.iter_mut().find(|(rk, _)| *rk == key) {
                Some(slot) => slot.1 = v,
                None => row.push((key, v)),
            }
        }
        println_flush(&pyjson::dumps(&sorted(&Value::Dict(row)), None));
    }
}

pub(crate) fn println_flush(line: &str) {
    let mut out = std::io::stdout().lock();
    best_effort::said(out.write_all(line.as_bytes()));
    best_effort::said(out.write_all(b"\n"));
    best_effort::said(out.flush());
}

/// `sort_keys=True`: every dict's items by key, recursively.
pub(crate) fn sorted(v: &Value) -> Value {
    match v {
        Value::Dict(items) => {
            let mut items: Vec<(Vec<u32>, Value)> =
                items.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Dict(items)
        }
        Value::List(items) => Value::List(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

pub(crate) fn compact(v: &Value) -> String {
    let mut out = String::new();
    pyjson::dump_compact(&mut out, &sorted(v));
    out
}
