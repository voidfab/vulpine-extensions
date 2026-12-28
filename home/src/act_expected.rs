//! Measured acknowledgement expectations; the act path owns execution and policy.

use crate::py::{self, int, s};
use crate::pyjson::{lossy, Value};

/// What a measured ack must read back: a value, or one of several states.
#[derive(Clone)]
pub(super) enum Want {
    Str(String),
    Int(i64),
    Bool(bool),
    OneOf(&'static [&'static str]),
    /// A temperature, met within a tenth of a degree (the upstream may read it back as 72 or 72.0).
    Degrees(f64),
}

pub(super) type Expected = Option<Vec<(&'static str, Want)>>;

fn want_repr(w: &Want) -> String {
    match w {
        Want::Str(t) => py::repr(t),
        Want::Int(n) => n.to_string(),
        Want::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Want::Degrees(x) => py::text(&py::float(*x)),
        Want::OneOf(list) => format!(
            "({})",
            list.iter()
                .map(|x| py::repr(x))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub(super) fn expected_repr(e: &[(&'static str, Want)]) -> String {
    format!(
        "{{{}}}",
        e.iter()
            .map(|(k, w)| format!("'{k}': {}", want_repr(w)))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `expected_met(expected, after)`.
pub(super) fn expected_met(expected: &Expected, after: &Value) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    for (key, want) in expected {
        let have = after.get(key);
        let ok = match want {
            Want::OneOf(list) => {
                matches!(have, Some(Value::Str(t)) if list.contains(&lossy(t).as_str()))
            }
            Want::Int(n) if *key == "brightness" || *key == "volume" => match have {
                Some(Value::Int(d)) => d.parse::<i64>().is_ok_and(|h| (h - n).abs() <= 2),
                Some(Value::Bool(b)) => (i64::from(*b) - n).abs() <= 2,
                _ => false,
            },
            Want::Int(n) => have.is_some_and(|h| py::py_eq(h, &int(*n))),
            Want::Degrees(x) => have
                .filter(|h| matches!(h, Value::Int(_) | Value::Float(_)))
                .is_some_and(|h| (py::as_f64(h) - x).abs() < 0.1),
            Want::Str(t) => have.is_some_and(|h| py::py_eq(h, &s(t))),
            Want::Bool(b) => have.is_some_and(|h| py::py_eq(h, &Value::Bool(*b))),
        };
        if !ok {
            return false;
        }
    }
    true
}
