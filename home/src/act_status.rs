//! The read-only `status` view of a subject: every kind but person and camera answers with
//! closed words and numbers, never upstream prose.

use crate::net::PyErr;
use crate::py::{self, dict, get, getv, is_number, or_dict, s, set, text};
use crate::pyjson::Value;

/// The kinds `status` never reads here (a person's whereabouts and a camera's picture are not status words).
pub(crate) fn status_reads(kind: &str) -> bool {
    !matches!(kind, "person" | "camera")
}

/// A number the way a receipt says it: whole numbers as integers, others to one decimal; None for NaN or infinity.
fn closed_number(x: f64) -> Option<Value> {
    if !x.is_finite() || x.abs() > 1.0e9 {
        return None;
    }
    let tenth = (x * 10.0).round() / 10.0;
    Some(if tenth.fract() == 0.0 {
        py::int(tenth as i64)
    } else {
        py::float(tenth)
    })
}

/// A short closed word from upstream text (lowercase letters, digits, space, underscore, hyphen), else None. Vendor
/// prose and payloads never pass.
fn closed_word(text: &str, max: usize) -> Option<String> {
    let t = text.trim();
    let ok = !t.is_empty()
        && t.chars().count() <= max
        && t.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ' ' | '_' | '-'));
    ok.then(|| t.replace('_', " "))
}

/// The unit of a sensor reading, kept only when short and plain (`°C`, `%`, `W`, `lx`, `ppm`).
fn closed_unit(text: &str) -> Option<String> {
    let t = text.trim();
    let ok = !t.is_empty()
        && t.chars().count() <= 6
        && t.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '°' | '%' | '/' | 'µ' | '³' | '²'));
    ok.then(|| t.to_string())
}

/// The color word of a light's reported color: from `hs_color`, or `rgb_color`; None when it reports none.
fn colour_word(attrs: &Value) -> Result<Option<&'static str>, PyErr> {
    let hs = match get(attrs, "hs_color")? {
        Some(Value::List(l)) if l.len() >= 2 && is_number(l.first()) && is_number(l.get(1)) => {
            Some((py::as_f64(&l[0]), py::as_f64(&l[1])))
        }
        _ => None,
    };
    let (hue, sat) = match hs {
        Some(pair) => pair,
        None => match get(attrs, "rgb_color")? {
            Some(Value::List(l))
                if l.len() >= 3 && l.iter().take(3).all(|v| is_number(Some(v))) =>
            {
                let (r, g, b) = (
                    py::as_f64(&l[0]) / 255.0,
                    py::as_f64(&l[1]) / 255.0,
                    py::as_f64(&l[2]) / 255.0,
                );
                let max = r.max(g).max(b);
                let min = r.min(g).min(b);
                let d = max - min;
                let hue = if d == 0.0 {
                    0.0
                } else if max == r {
                    60.0 * (((g - b) / d).rem_euclid(6.0))
                } else if max == g {
                    60.0 * ((b - r) / d + 2.0)
                } else {
                    60.0 * ((r - g) / d + 4.0)
                };
                (hue, if max == 0.0 { 0.0 } else { d / max * 100.0 })
            }
            _ => return Ok(None),
        },
    };
    if !hue.is_finite() || !sat.is_finite() {
        return Ok(None);
    }
    if sat < 12.0 {
        return Ok(Some("white"));
    }
    let h = hue.rem_euclid(360.0);
    Ok(Some(match h {
        h if !(15.0..345.0).contains(&h) => "red",
        h if h < 45.0 => "orange",
        h if h < 70.0 => "yellow",
        h if h < 165.0 => "green",
        h if h < 195.0 => "cyan",
        h if h < 255.0 => "blue",
        h if h < 290.0 => "purple",
        _ => "pink",
    }))
}

/// What `status` answers for any subject, as closed words and numbers (never the upstream payload):
/// `before` is the kind's summary; this adds what the entity's domain reports (a light's color and color
/// temperature, a cover's position, a climate's temperatures, a sensor's reading and unit). An upstream that cannot
/// report (`unavailable`, `unknown`) says `reports: false` and nothing else.
pub(crate) fn status_view(
    entity: &str,
    kind: &str,
    raw: &Value,
    before: Value,
) -> Result<Value, PyErr> {
    if kind == "lock" {
        return Ok(before); // battery and last event ride `before`
    }
    let mut out = before;
    let state = text(&getv(raw, "state")?).to_lowercase();
    if matches!(state.as_str(), "" | "unknown" | "unavailable" | "none") {
        return Ok(dict(vec![
            (
                "state",
                s(if state == "unavailable" {
                    "unavailable"
                } else {
                    "unknown"
                }),
            ),
            ("reports", Value::Bool(false)),
        ]));
    }
    let attrs = or_dict(get(raw, "attributes")?);
    let domain = entity.split('.').next().unwrap_or("");
    let number = |key: &str| -> Result<Option<Value>, PyErr> {
        Ok(match get(&attrs, key)? {
            Some(v) if is_number(Some(v)) && !matches!(v, Value::Bool(_)) => {
                closed_number(py::as_f64(v))
            }
            _ => None,
        })
    };
    match (kind, domain) {
        ("light", _) => {
            if state == "on" {
                if let Some(c) = colour_word(&attrs)? {
                    set(&mut out, "colour", s(c));
                }
                if let Some(k) = number("color_temp_kelvin")? {
                    set(&mut out, "color_temp_k", k);
                }
            }
        }
        (_, "cover") => {
            if let Some(p) = number("current_position")? {
                set(&mut out, "position", p);
            }
        }
        (_, "climate") => {
            if let Some(t) = number("current_temperature")? {
                set(&mut out, "temperature", t);
            }
            if let Some(t) = number("temperature")? {
                set(&mut out, "target", t);
            }
            if let Some(a) = get(&attrs, "hvac_action")? {
                if let Some(word) = closed_word(&text(a).to_lowercase(), 16) {
                    set(&mut out, "action", s(&word));
                }
            }
        }
        (_, "sensor") => {
            match state.parse::<f64>().ok().and_then(closed_number) {
                Some(v) => {
                    set(&mut out, "state", s("reading"));
                    set(&mut out, "value", v);
                    if let Some(u) = get(&attrs, "unit_of_measurement")? {
                        if let Some(u) = closed_unit(&text(u)) {
                            set(&mut out, "unit", s(&u));
                        }
                    }
                }
                None => {
                    // A word reading ("home", "idle") passes only when short and plain; prose is dropped.
                    if closed_word(&state, 24).is_none() {
                        set(&mut out, "state", s("unknown"));
                        set(&mut out, "reports", Value::Bool(false));
                    }
                }
            }
        }
        _ => {}
    }
    // Any other kind or domain: the closed state word alone (`before`), unless it is prose.
    if kind == "other" && !matches!(domain, "sensor") && closed_word(&state, 24).is_none() {
        set(&mut out, "state", s("unknown"));
        set(&mut out, "reports", Value::Bool(false));
    }
    Ok(out)
}
