//! `tag`: AprilTag ground truth for the camera checks. The ids and the camera are checked as the
//! Python checks them; the detector is not ported (it is `pupil_apriltags`, a Python package the host may carry), so
//! the verb answers `detector_unavailable` (exit 4) before any fetch, as visionctl does on a host without numpy.

use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::s;

/// `TAG_FAMILIES`: the family's id count.
pub fn family_size(family: &str) -> Option<u64> {
    match family {
        "tag16h5" => Some(30),
        "tag25h9" => Some(35),
        "tag36h11" => Some(587),
        _ => None,
    }
}

const TAG_IDS_MAX: usize = 16;

/// `parse_tag_ids(text, family)`: the ids, or the ValueError's message.
pub fn parse_tag_ids(text: &str, family: &str) -> Result<Vec<String>, String> {
    let size = family_size(family)
        .ok_or_else(|| format!("unknown tag family {}", pyjson::repr_str(&str_of(family))))?;
    let mut ids: Vec<String> = Vec::new();
    for part in text.split(',') {
        let part = py::strip(part);
        if !py::isdigit(&part) {
            return Err(format!(
                "tag id {} is not a non-negative integer",
                pyjson::repr_str(&str_of(&part))
            ));
        }
        let digits =
            pyjson::py_int(&str_of(&part)).ok_or_else(|| pyjson::int_error(&str_of(&part)))?;
        let value = digits.parse::<u64>().unwrap_or(u64::MAX);
        if value >= size {
            return Err(format!(
                "tag id {digits} is outside {family} (0-{})",
                size - 1
            ));
        }
        if !ids.contains(&digits) {
            ids.push(digits);
        }
    }
    if ids.is_empty() || ids.len() > TAG_IDS_MAX {
        return Err(format!("name 1-{TAG_IDS_MAX} tag ids"));
    }
    Ok(ids)
}

/// `tag_rows(ids, reason)`: every id `unknown`.
pub fn tag_rows(ids: &[String], reason: &str) -> Value {
    Value::List(
        ids.iter()
            .map(|id| {
                py::dict(vec![
                    ("id", Value::Int(id.clone())),
                    ("state", s("unknown")),
                    ("present", Value::Null),
                    ("reason", s(reason)),
                    ("pose_hint", Value::Null),
                ])
            })
            .collect(),
    )
}

/// The `load_tag_detector` refusal, worded as the Python's ImportError names its first missing module.
pub const DETECTOR_MISSING: &str = "the AprilTag detector is not installed on this host (numpy)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked_like_the_python() {
        assert_eq!(parse_tag_ids(" 3, 7,3", "tag16h5").unwrap(), vec!["3", "7"]);
        assert_eq!(
            parse_tag_ids("3,x", "tag16h5").unwrap_err(),
            "tag id 'x' is not a non-negative integer"
        );
        assert_eq!(
            parse_tag_ids("30", "tag16h5").unwrap_err(),
            "tag id 30 is outside tag16h5 (0-29)"
        );
        assert_eq!(
            parse_tag_ids("", "tag16h5").unwrap_err(),
            "tag id '' is not a non-negative integer"
        );
        let many: Vec<String> = (0..17).map(|i| i.to_string()).collect();
        assert_eq!(
            parse_tag_ids(&many.join(","), "tag16h5").unwrap_err(),
            "name 1-16 tag ids"
        );
    }
}
