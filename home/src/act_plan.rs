//! The service call a verb plans (`plan_act`: domain, service, data and the measured expectation) and its way back
//! (`undo_for`), with the climate kind's setpoint beside the others.

use super::expected::{Expected, Want};
use crate::net::PyErr;
use crate::py::{self, dict, int, s, set};
use crate::pyjson::{lossy, Value};

fn value_f64(value: &Option<Value>) -> f64 {
    match value {
        Some(v) if v.truthy() => py::as_f64(v),
        _ => 0.0,
    }
}

fn finite_f64(value: &Option<Value>) -> Result<f64, PyErr> {
    let n = value_f64(value);
    if !n.is_finite() {
        return Err(py::value_error("numeric value must be finite"));
    }
    Ok(n)
}

/// `plan_act(...)`: (domain, service, data, expected).
pub(super) fn plan_act(
    kind: &str,
    verb: &str,
    value: &Option<Value>,
    entity: &str,
    before: &Value,
    stream: Option<&str>,
) -> Result<(String, String, Value, Expected), PyErr> {
    let domain = entity.split('.').next().unwrap_or("").to_string();
    let mut data = dict(vec![("entity_id", s(entity))]);
    let want = |pairs: Vec<(&'static str, Want)>| Some(pairs);
    if kind == "light" || kind == "switch" {
        if verb == "brightness" {
            let n = finite_f64(value)?;
            set(&mut data, "brightness_pct", int(n.trunc() as i64));
            return Ok((
                domain,
                "turn_on".into(),
                data,
                want(vec![
                    ("state", Want::Str("on".into())),
                    ("brightness", Want::Int(n.trunc() as i64)),
                ]),
            ));
        }
        if verb == "toggle" {
            let on = matches!(before.get("state"), Some(Value::Str(t)) if lossy(t) == "on");
            return Ok((
                domain,
                "toggle".into(),
                data,
                want(vec![(
                    "state",
                    Want::Str(if on { "off" } else { "on" }.into()),
                )]),
            ));
        }
        let service = if verb == "on" { "turn_on" } else { "turn_off" };
        return Ok((
            domain,
            service.into(),
            data,
            want(vec![("state", Want::Str(verb.into()))]),
        ));
    }
    if kind == "scene" {
        return Ok(("scene".into(), "turn_on".into(), data, None));
    }
    if kind == "media_player" {
        return Ok(match verb {
            "play" => (
                domain,
                "media_play".into(),
                data,
                want(vec![("state", Want::Str("playing".into()))]),
            ),
            "play_station" => {
                let Some(stream) = stream else {
                    return Err(py::value_error("play_station has no resolved stream"));
                };
                set(&mut data, "media_content_id", s(stream));
                set(&mut data, "media_content_type", s("music"));
                (
                    domain,
                    "play_media".into(),
                    data,
                    want(vec![("state", Want::Str("playing".into()))]),
                )
            }
            "pause" => (
                domain,
                "media_pause".into(),
                data,
                want(vec![("state", Want::Str("paused".into()))]),
            ),
            "stop" => (
                domain,
                "media_stop".into(),
                data,
                want(vec![("state", Want::OneOf(&["idle", "off", "paused"]))]),
            ),
            "volume" => {
                let n = finite_f64(value)?;
                set(
                    &mut data,
                    "volume_level",
                    Value::Float(py::py_round_n(n / 100.0, 2)),
                );
                (
                    domain,
                    "volume_set".into(),
                    data,
                    want(vec![("volume", Want::Int(n.trunc() as i64))]),
                )
            }
            _ => {
                let mute = verb == "mute";
                set(&mut data, "is_volume_muted", Value::Bool(mute));
                (
                    domain,
                    "volume_mute".into(),
                    data,
                    want(vec![("muted", Want::Bool(mute))]),
                )
            }
        });
    }
    if kind == "climate" && super::climate::is_setpoint(verb) {
        let n = finite_f64(value)?;
        // `value` is the absolute target act_one worked out from the before read.
        set(&mut data, "temperature", super::climate::degrees(n));
        return Ok((
            "climate".into(),
            "set_temperature".into(),
            data,
            want(vec![("target", Want::Degrees(n))]),
        ));
    }
    if kind == "lock" && (verb == "lock" || verb == "unlock") {
        let target = if verb == "lock" { "locked" } else { "unlocked" };
        return Ok((
            "lock".into(),
            verb.into(),
            data,
            want(vec![("state", Want::Str(target.into()))]),
        ));
    }
    Err(py::value_error(format!(
        "kind {} has no verbs",
        py::repr(kind)
    )))
}

/// `undo_for(kind, verb, before)`.
pub(super) fn undo_for(kind: &str, verb: &str, before: &Value) -> Value {
    let state = match before.get("state") {
        Some(Value::Str(t)) => Some(lossy(t)),
        _ => None,
    };
    let state = state.as_deref();
    let verb_only = |v: &str| dict(vec![("verb", s(v))]);
    match kind {
        "light" | "switch" => {
            if matches!(verb, "on" | "off" | "toggle") {
                return match state {
                    Some("on") => verb_only("on"),
                    Some("off") => verb_only("off"),
                    _ => Value::Null,
                };
            }
            if verb == "brightness" {
                if let Some(b @ Value::Int(_)) = before.get("brightness") {
                    return dict(vec![("verb", s("brightness")), ("value", b.clone())]);
                }
            }
            Value::Null
        }
        "media_player" => match verb {
            "play" if matches!(state, Some("paused" | "idle")) => verb_only("pause"),
            "pause" if state == Some("playing") => verb_only("play"),
            "play_station" => {
                if state != Some("playing") {
                    verb_only("stop")
                } else {
                    Value::Null
                }
            }
            "volume" => match before.get("volume") {
                Some(v @ Value::Int(_)) => dict(vec![("verb", s("volume")), ("value", v.clone())]),
                _ => Value::Null,
            },
            "mute" => verb_only("unmute"),
            "unmute" => verb_only("mute"),
            _ => Value::Null,
        },
        "lock" if verb == "unlock" && state == Some("locked") => verb_only("lock"),
        "climate" => match before.get("target") {
            Some(t @ (Value::Int(_) | Value::Float(_))) => {
                dict(vec![("verb", s(super::climate::SET)), ("value", t.clone())])
            }
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_act_rejects_non_finite_numeric_values() {
        let before = dict(vec![]);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let v = Some(Value::Float(bad));
            assert!(plan_act("light", "brightness", &v, "light.a", &before, None).is_err());
            assert!(plan_act(
                "media_player",
                "volume",
                &v,
                "media_player.a",
                &before,
                None
            )
            .is_err());
            assert!(
                plan_act("climate", "set_temperature", &v, "climate.a", &before, None).is_err()
            );
        }
    }
}
