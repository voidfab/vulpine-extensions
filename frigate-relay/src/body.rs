//! The body: one `frigate/reviews` message to the signed alert's JSON, or why it is not sent.

use super::*;

pub(crate) fn is_tag_char(c: u32) -> bool {
    matches!(c, 0x61..=0x7A | 0x30..=0x39 | 0x5F | 0x2D)
}

/// `TAG.sub("_", str(text).strip().lower()).strip("_")` (only ASCII survives the substitution, so `lower()` matters
/// only where it lands in ASCII: A-Z, U+0130 and U+212A).
pub fn tag(text: &[u32]) -> String {
    let mut lowered: Vec<u32> = Vec::new();
    for &c in py_strip_cp(text) {
        match c {
            0x41..=0x5A => lowered.push(c + 0x20),
            0x130 => lowered.extend([0x69, 0x307]),
            0x212A => lowered.push(0x6B),
            _ => lowered.push(c),
        }
    }
    let mut out = String::new();
    let mut in_run = false;
    for c in lowered {
        if is_tag_char(c) {
            out.push(char::from_u32(c).unwrap_or('_'));
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out.trim_matches('_').to_string()
}

pub fn primary_object(objects: &[Vec<u32>]) -> String {
    let names: Vec<String> = objects
        .iter()
        .map(|o| tag(o))
        .filter(|t| !t.is_empty())
        .collect();
    for wanted in OBJECT_ORDER {
        for name in &names {
            if name == wanted || name.starts_with(&format!("{wanted}-")) {
                return wanted.to_string();
            }
        }
    }
    names
        .first()
        .cloned()
        .unwrap_or_else(|| "alert".to_string())
}

pub fn kind_for(objects: &[Vec<u32>], camera: &[u32]) -> String {
    let camera_tag = tag(camera);
    let kind = format!(
        "{}.{}",
        primary_object(objects),
        if camera_tag.is_empty() {
            "camera"
        } else {
            &camera_tag
        }
    );
    let cut: String = kind.chars().take(KIND_MAX).collect();
    cut.trim_end_matches(['.', '_', '-']).to_string()
}

/// `ID_OK.match(s)`: `^[A-Za-z0-9_:.-]{1,128}\Z` (no trailing newline is allowed).
pub fn id_ok(s: &[u32]) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.iter().all(
            |&c| matches!(c, 0x41..=0x5A | 0x61..=0x7A | 0x30..=0x39 | 0x5F | 0x3A | 0x2E | 0x2D),
        )
}

/// `_clean_field(text)`: control characters (C0, DEL, C1) removed, stripped, cut to 128 characters.
pub(crate) fn clean_field(text: &[u32]) -> Vec<u32> {
    let kept: Vec<u32> = text
        .iter()
        .copied()
        .filter(|&c| !(c <= 0x1F || (0x7F..=0x9F).contains(&c)))
        .collect();
    let mut out = py_strip_cp(&kept).to_vec();
    out.truncate(MAX_FIELD_CHARS);
    out
}

/// `x or default`, Python's truthiness.
pub(crate) fn or_default(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| v.truthy())
}

/// `value if isinstance(value, list) else []` for one key of `data`.
pub(crate) fn list_of(data: &Value, key: &str) -> Vec<Value> {
    match data.get(key) {
        Some(Value::List(items)) => items.clone(),
        _ => Vec::new(),
    }
}

pub(crate) fn strs(items: Vec<Value>) -> Vec<Vec<u32>> {
    items
        .into_iter()
        .filter_map(|v| match v {
            Value::Str(s) => Some(s),
            _ => None,
        })
        .collect()
}

pub(crate) fn str_list(items: &[Vec<u32>]) -> Value {
    Value::List(items.iter().map(|s| Value::Str(s.clone())).collect())
}

/// One `frigate/reviews` message -> (the body to send, "alert") or (None, why it is not sent).
pub fn review_body(message: &Value) -> Result<(Option<Value>, &'static str), Crash> {
    let phase = or_default(message.get("type"))
        .map(py_str)
        .unwrap_or_default();
    let empty = Value::Dict(Vec::new());
    let after = or_default(message.get("after")).unwrap_or(&empty);
    let Value::Dict(_) = after else {
        return Ok((None, "malformed"));
    };
    let review = match after.get("id") {
        Some(Value::Str(s)) if id_ok(s) => s.clone(),
        _ => return Ok((None, "malformed")),
    };
    let camera = match after.get("camera") {
        Some(Value::Str(s)) if !s.is_empty() => s.clone(),
        _ => return Ok((None, "malformed")),
    };
    if phase != str_of("new") && phase != str_of("update") {
        return Ok((None, "ended"));
    }
    let severity = or_default(after.get("severity"))
        .map(py_str)
        .unwrap_or_default();
    if severity != str_of("alert") {
        return Ok((None, "detection"));
    }
    let data = match after.get("data") {
        Some(d @ Value::Dict(_)) => d,
        _ => &empty,
    };
    let cleaned = |key: &str| -> Vec<Vec<u32>> {
        strs(list_of(data, key))
            .iter()
            .map(|s| clean_field(s))
            .filter(|s| !s.is_empty())
            .collect()
    };
    let objects = cleaned("objects");
    let detections: Vec<Vec<u32>> = strs(list_of(data, "detections"))
        .into_iter()
        .filter(|d| id_ok(d))
        .take(16)
        .collect();
    let start_time = match after.get("start_time") {
        Some(v @ Value::Int(_)) => v.clone(),
        Some(v @ Value::Float(x)) if x.is_finite() => v.clone(),
        _ => Value::Null,
    };
    let clean_camera = clean_field(&camera);
    if clean_camera.is_empty() {
        return Ok((None, "malformed"));
    }
    let kind = kind_for(&objects, &clean_camera);
    let zones: Vec<Vec<u32>> = cleaned("zones").into_iter().take(16).collect();
    let objects16: Vec<Vec<u32>> = objects.into_iter().take(16).collect();
    let body = Value::Dict(vec![
        (str_of("type"), Value::str(&kind)),
        (str_of("severity"), Value::str("alert")),
        (str_of("camera"), Value::Str(clean_camera)),
        (str_of("objects"), str_list(&objects16)),
        (str_of("zones"), str_list(&zones)),
        (str_of("detections"), str_list(&detections)),
        (str_of("review"), Value::Str(review)),
        (str_of("start_time"), start_time),
    ]);
    Ok((Some(body), "alert"))
}

pub fn probe_body(now_s: i64) -> Value {
    Value::Dict(vec![
        (str_of("type"), Value::str(PROBE_KIND)),
        (str_of("severity"), Value::str("probe")),
        (str_of("detections"), Value::List(Vec::new())),
        (str_of("sent_at"), Value::int(now_s)),
    ])
}
