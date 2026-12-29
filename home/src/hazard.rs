//! The hazard gate: which subjects an act may touch only after the operator's confirmation, by a word in
//! their names or by the map's own `"tier": "confirm"`. `act_one` asks it before every act, so `undo`, `restore` and a
//! room's group go through it too.

use super::flag_on;
use crate::net::PyErr;
use crate::py::{self, get, is_true, lower, s, text};
use crate::pyjson::{lossy, Value};

const HAZARD_TOKENS: [&str; 35] = [
    "heater",
    "heat",
    "garage",
    "door",
    "gate",
    "sprinkler",
    "irrigation",
    "valve",
    "water",
    "pump",
    "pool",
    "oven",
    "stove",
    "kettle",
    "iron",
    "furnace",
    "boiler",
    "hvac",
    "thermostat",
    "damper",
    "lock",
    "unlock",
    "deadbolt",
    "alarm",
    "siren",
    "vacuum",
    "automation",
    "schedule",
    "fridge",
    "freezer",
    "refrigerator",
    "aquarium",
    "router",
    "server",
    "medical",
];

pub fn hazard_direction(verb: &str) -> &'static str {
    if verb == "off" || verb == "close" {
        "off"
    } else {
        "on"
    }
}

/// `hazard_token(*texts)`: the first hazard token any of the names carries.
pub fn hazard_token(texts: &[Option<&Value>]) -> Option<String> {
    let words: Vec<Vec<String>> = texts
        .iter()
        .map(|t| match t {
            Some(v) if v.truthy() => py::split_not(&lower(&text(v)), ""),
            _ => Vec::new(),
        })
        .collect();
    let has_door = words.iter().flatten().any(|w| {
        matches!(
            w.trim_end_matches(|c: char| c.is_ascii_digit()),
            "door" | "doors"
        )
    });
    for list in &words {
        for word in list {
            let base = word.trim_end_matches(|c: char| c.is_ascii_digit());
            if (base == "ga" || base == "gar") && has_door {
                return Some("garage".to_string());
            }
            if matches!(base, "heating" | "heated") {
                return Some("heat".to_string());
            }
            if HAZARD_TOKENS.contains(&base) {
                return Some(base.to_string());
            }
            if let Some(stem) = base.strip_suffix('s') {
                if HAZARD_TOKENS.contains(&stem) {
                    return Some(stem.to_string());
                }
            }
        }
    }
    None
}

/// `subject_hazard(home, subject, spec)`: the hazard word, `map` for a row marked `"tier": "confirm"`, or None.
///
/// the Python original read switches only. Here the tier holds on every kind, and the names are read
/// on whatever can switch a hazard: a switch, a plug on a light row and a scene (which may open a lock or a cover). A
/// scene's contents are unknown here, so one with an innocent name needs the tier.
///
/// A lock is left out: its `unlock` already needs a confirm code, and `lock` only makes the house safer.
pub fn subject_hazard(home: &Value, subject: &str, spec: &Value) -> Result<Option<String>, PyErr> {
    if !flag_on(home, "hazard_denylist") || is_true(get(spec, "allow_hazard")?) {
        return Ok(None);
    }
    let kind = str_field(spec, "kind")?;
    if kind == "lock" {
        return Ok(None);
    }
    let plug = kind == "light" && str_field(spec, "entity")?.starts_with("switch.");
    if plug || kind == "switch" || kind == "scene" {
        let subject_v = s(subject);
        let names = [get(spec, "entity")?, get(spec, "label")?, Some(&subject_v)];
        if let Some(token) = hazard_token(&names) {
            return Ok(Some(token));
        }
    }
    Ok((str_field(spec, "tier")? == "confirm").then(|| "map".to_string()))
}

/// A row's text field, empty when it is missing or no string.
fn str_field(spec: &Value, key: &str) -> Result<String, PyErr> {
    Ok(match get(spec, key)? {
        Some(Value::Str(t)) => lossy(t),
        _ => String::new(),
    })
}
