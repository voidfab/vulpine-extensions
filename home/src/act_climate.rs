//! A climate subject's setpoint. `set_temperature` takes the target itself; `step_temperature`
//! takes a signed change from the target the thermostat holds now ("two degrees cooler" is -2, "make it warmer" +1
//! or the step the operator named). Both become one `climate.set_temperature` call with an absolute `temperature`,
//! read back as the subject's `target`. A target outside any thermostat's band, or outside the entity's own
//! `min_temp` / `max_temp`, is refused with `setpoint_out_of_range` before any call; a thermostat that holds no single
//! target (a heat-cool range, or off with none) is refused with `no_setpoint`.

use crate::net::PyErr;
use crate::py::{self, dict, get, int, is_number, or_dict, s, set, text};
use crate::pyjson::Value;

pub(super) const SET: &str = "set_temperature";
pub(super) const STEP: &str = "step_temperature";
/// Any thermostat in either unit (Celsius 5..35, Fahrenheit 41..95): the hard band, whatever the upstream says.
pub(super) const HARD_MIN: f64 = 5.0;
pub(super) const HARD_MAX: f64 = 95.0;
/// The largest change one `step_temperature` makes.
pub(super) const STEP_MAX: f64 = 10.0;

/// A refusal's receipt items (`error`, `reason` and what it names).
pub(super) type Refusal = Vec<(&'static str, Value)>;

/// Whether the verb is a setpoint verb.
pub(super) fn is_setpoint(verb: &str) -> bool {
    verb == SET || verb == STEP
}

fn number(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| is_number(Some(v)) && !matches!(v, Value::Bool(_)))
        .map(py::as_f64)
        .filter(|x| x.is_finite())
}

/// A temperature the way a receipt says it: whole degrees as integers, else to one decimal.
pub(super) fn degrees(x: f64) -> Value {
    let tenth = (x * 10.0).round() / 10.0;
    if tenth.fract() == 0.0 {
        int(tenth as i64)
    } else {
        py::float(tenth)
    }
}

/// The check before any read: the words of a refusal (`bad_value`), or None.
pub(super) fn value_problem(verb: &str, value: Option<&Value>) -> Option<String> {
    let Some(x) = number(value) else {
        return Some(if verb == SET {
            format!("{SET} needs the target temperature as value")
        } else {
            format!("{STEP} needs the change in degrees as value (negative is cooler)")
        });
    };
    if verb == SET && !(HARD_MIN..=HARD_MAX).contains(&x) {
        return Some(format!(
            "{SET} needs a target between {HARD_MIN} and {HARD_MAX} degrees"
        ));
    }
    if verb == STEP && (x == 0.0 || x.abs() > STEP_MAX) {
        return Some(format!(
            "{STEP} needs a change of at most {STEP_MAX} degrees, not zero"
        ));
    }
    None
}

/// What a climate subject's receipt shows: its state word, the target it holds and the room's temperature.
pub(super) fn summary(raw: &Value) -> Result<Value, PyErr> {
    let attrs = or_dict(get(raw, "attributes")?);
    let mut out = dict(vec![(
        "state",
        s(&text(raw.get("state").unwrap_or(&Value::Null))),
    )]);
    if let Some(t) = number(get(&attrs, "temperature")?) {
        set(&mut out, "target", degrees(t));
    }
    if let Some(t) = number(get(&attrs, "current_temperature")?) {
        set(&mut out, "temperature", degrees(t));
    }
    Ok(out)
}

/// The absolute target one setpoint verb asks for, from the thermostat's before read: Ok(target), or Err with the
/// refusal's items (`no_setpoint`, `setpoint_out_of_range`).
pub(super) fn target(
    subject: &str,
    verb: &str,
    value: f64,
    raw: &Value,
) -> Result<Result<f64, Refusal>, PyErr> {
    let attrs = or_dict(get(raw, "attributes")?);
    let Some(current) = number(get(&attrs, "temperature")?) else {
        return Ok(Err(vec![
            (
                "error",
                s(&format!(
                    "{subject} holds no single target temperature (a range, or none while off)"
                )),
            ),
            ("reason", s("no_setpoint")),
        ]));
    };
    let asked = if verb == STEP { current + value } else { value };
    let step = number(get(&attrs, "target_temp_step")?)
        .filter(|x| *x > 0.0)
        .unwrap_or(0.5);
    let wanted = (asked / step).round() * step;
    let low = number(get(&attrs, "min_temp")?).map_or(HARD_MIN, |m| m.max(HARD_MIN));
    let high = number(get(&attrs, "max_temp")?).map_or(HARD_MAX, |m| m.min(HARD_MAX));
    if !(low..=high).contains(&wanted) {
        return Ok(Err(vec![
            (
                "error",
                s(&format!(
                    "{subject} takes a target between {} and {}, not {}",
                    text(&degrees(low)),
                    text(&degrees(high)),
                    text(&degrees(wanted))
                )),
            ),
            ("reason", s("setpoint_out_of_range")),
            ("min", degrees(low)),
            ("max", degrees(high)),
            ("asked", degrees(wanted)),
        ]));
    }
    Ok(Ok(wanted))
}

#[cfg(test)]
#[path = "act_climate_tests.rs"]
mod tests;
