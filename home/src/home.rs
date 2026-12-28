//! The home map (`home.json`) and the vocabulary homectl reduces the upstream into: `load_map` with
//! its refusals, zones, the alias cache, the kinds and occupants, the light capabilities, the hazard denylist, the
//! events-in reduction (`reduce`, `camera_row`, `seed_rows`, `change_rows`), as the Python original has them.

use crate::net::PyErr;
use crate::py::{
    self, dict, get, getv, int, is_false, is_number, is_true, items, iter, lower, or_dict, repr, s,
    set, text,
};
use crate::pyjson::{self, lossy, str_of, Value};
use crate::Ctx;

pub const KINDS: [&str; 10] = [
    "media_player",
    "light",
    "switch",
    "scene",
    "occupancy",
    "person",
    "camera",
    "lock",
    "climate",
    "other",
];
pub const ALIAS_FILE_NAME: &str = "home-aliases.json";
pub const FILLER_WORDS: [&str; 10] = [
    "the", "a", "an", "my", "our", "in", "of", "on", "off", "please",
];

/// `VERBS[kind]`.
pub fn verbs_of(kind: &str) -> &'static [&'static str] {
    match kind {
        "light" => &["on", "off", "toggle", "brightness"],
        "switch" => &["on", "off", "toggle"],
        "scene" => &["on"],
        "media_player" => &[
            "play",
            "pause",
            "stop",
            "volume",
            "mute",
            "unmute",
            "play_station",
        ],
        "lock" => &["status", "lock", "unlock"],
        "climate" => &["set_temperature", "step_temperature"],
        _ => &[],
    }
}

/// A subject's kind as `spec.get("kind", "other")`, read as text (a non-string kind never names a known one).
pub fn kind_of(spec: &Value) -> Result<String, PyErr> {
    Ok(match get(spec, "kind")? {
        None => "other".to_string(),
        Some(Value::Str(k)) => lossy(k),
        Some(other) => format!("\u{0}{}", pyjson::repr(other)),
    })
}

/// `home.get(flag, True) is not False`.
pub fn flag_on(home: &Value, flag: &str) -> bool {
    !is_false(home.get(flag))
}

pub fn radio_enabled(home: &Value) -> bool {
    flag_on(home, "radio")
}

/// `kind_verbs`: the kind's closed vocabulary under the map's rollback flags.
pub fn kind_verbs(home: &Value, kind: &str) -> Vec<String> {
    verbs_of(kind)
        .iter()
        .filter(|v| **v != "play_station" || radio_enabled(home))
        .map(|v| v.to_string())
        .collect()
}

/// `light_capabilities(attrs)`: None when the upstream does not say.
pub fn light_capabilities(attrs: &Value) -> Result<Option<Vec<&'static str>>, PyErr> {
    let attrs = or_dict(Some(attrs));
    let modes = get(&attrs, "supported_color_modes")?.cloned();
    let Some(Value::List(modes)) = modes else {
        return Ok(None);
    };
    if modes.is_empty() {
        return Ok(None);
    }
    let modes: Vec<String> = modes.iter().map(text).collect();
    let has = |set: &[&str]| modes.iter().any(|m| set.contains(&m.as_str()));
    let mut caps = Vec::new();
    if has(&[
        "brightness",
        "color_temp",
        "hs",
        "rgb",
        "rgbw",
        "rgbww",
        "xy",
        "white",
    ]) {
        caps.push("brightness");
    }
    if has(&["hs", "rgb", "rgbw", "rgbww", "xy"]) {
        caps.push("color");
    }
    if has(&["color_temp"]) {
        caps.push("color_temp");
    }
    Ok(Some(caps))
}

/// Whether a state's entity is a `switch.*` (a plug): the one domain a light row can sit in that never dims.
pub fn is_switch_entity(state: &Value) -> Result<bool, PyErr> {
    Ok(matches!(get(state, "entity_id")?, Some(Value::Str(t)) if lossy(t).starts_with("switch.")))
}

/// `subject_verbs(home, kind, raw)`.
pub fn subject_verbs(home: &Value, kind: &str, raw: Option<&Value>) -> Result<Vec<String>, PyErr> {
    let verbs = kind_verbs(home, kind);
    let raw = match raw {
        Some(r) if r.truthy() => r,
        _ => return Ok(verbs),
    };
    // A switch entity (a plug mapped as a light) cannot dim, whatever the light gate says.
    if kind == "light" && is_switch_entity(raw)? {
        return Ok(verbs.into_iter().filter(|v| v != "brightness").collect());
    }
    if kind != "light" || !flag_on(home, "gate_light_features") {
        return Ok(verbs);
    }
    let attrs = or_dict(get(raw, "attributes")?);
    let Some(caps) = light_capabilities(&attrs)? else {
        return Ok(verbs);
    };
    Ok(verbs
        .into_iter()
        .filter(|v| v != "brightness" || caps.contains(&"brightness"))
        .collect())
}

// ---------------------------------------------------------------- hazards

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

/// `subject_hazard(home, subject, spec)`.
pub fn subject_hazard(home: &Value, subject: &str, spec: &Value) -> Result<Option<String>, PyErr> {
    if !flag_on(home, "hazard_denylist") || is_true(get(spec, "allow_hazard")?) {
        return Ok(None);
    }
    if !matches!(get(spec, "kind")?, Some(Value::Str(k)) if lossy(k) == "switch") {
        return Ok(None);
    }
    let subject_v = s(subject);
    if let Some(token) =
        hazard_token(&[get(spec, "entity")?, get(spec, "label")?, Some(&subject_v)])
    {
        return Ok(Some(token));
    }
    let confirm = matches!(get(spec, "tier")?, Some(Value::Str(t)) if lossy(t) == "confirm");
    Ok(confirm.then(|| "map".to_string()))
}

// ---------------------------------------------------------------- vocabulary (upstream -> map)

pub fn media_state(state: Option<&str>) -> &'static str {
    match state.unwrap_or("") {
        "off" | "standby" => "off",
        "idle" | "on" => "idle",
        "playing" => "playing",
        "paused" | "buffering" => "paused",
        "unavailable" => "unavailable",
        _ => "unknown",
    }
}

/// `media_state(x)` of a decoded value (only a string can name a state).
pub fn media_state_v(state: Option<&Value>) -> &'static str {
    match state {
        Some(Value::Str(s)) => media_state(Some(&lossy(s))),
        Some(Value::Null) | None => media_state(None),
        Some(other) if !other.truthy() => media_state(None),
        Some(_) => "unknown",
    }
}

pub fn kind_for(entity: &str, device_class: Option<&Value>) -> &'static str {
    let domain = entity.split('.').next().unwrap_or("");
    let dc = |names: &[&str]| matches!(device_class, Some(Value::Str(d)) if names.contains(&lossy(d).as_str()));
    match domain {
        "media_player" => "media_player",
        "light" => "light",
        "switch" => "switch",
        "scene" => "scene",
        "lock" => "lock",
        "climate" => "climate",
        "event"
            if dc(&["doorbell", "motion"])
                || entity.ends_with("_ding")
                || entity.ends_with("_motion") =>
        {
            "camera"
        }
        "binary_sensor"
            if dc(&["occupancy", "motion", "presence"])
                || entity.ends_with("_occupancy")
                || entity.contains("motion") =>
        {
            "occupancy"
        }
        "person" | "device_tracker" => "person",
        _ => "other",
    }
}

/// `MAGIC_AREA.match(entity)`: the area part.
pub fn magic_area(entity: &str) -> Option<String> {
    let rest = entity.strip_prefix("binary_sensor.magic_areas_presence_tracking_")?;
    let rest = rest.strip_suffix('\n').unwrap_or(rest);
    if rest.contains('\n') {
        return None;
    }
    let area = rest.strip_suffix("_area_state")?;
    (!area.is_empty()).then(|| area.to_string())
}

fn animal_word(tail: &str) -> bool {
    const WORDS: [&str; 10] = [
        "dog", "dogs", "cat", "cats", "pet", "pets", "animal", "animals", "bird", "horse",
    ];
    let chars: Vec<char> = tail.chars().collect();
    for start in 0..chars.len() {
        if start > 0 && chars[start - 1] != '_' {
            continue;
        }
        for w in WORDS {
            let wc: Vec<char> = w.chars().collect();
            let end = start + wc.len();
            if end <= chars.len()
                && chars[start..end] == wc[..]
                && (end == chars.len() || chars[end] == '_' || py::at_end(&chars, end))
            {
                return true;
            }
        }
    }
    false
}

pub fn occupant_for(entity: &str, device_class: Option<&Value>) -> &'static str {
    if magic_area(entity).is_some() {
        return "all";
    }
    let tail = entity.rsplit('.').next().unwrap_or("");
    if animal_word(tail) {
        return "other";
    }
    if tail.contains("person") {
        return "person";
    }
    if tail.contains("car") {
        return "car";
    }
    if tail.contains("all_occupancy") || tail.ends_with("_occupancy") {
        return "all";
    }
    let motion_class = matches!(device_class, Some(Value::Str(d)) if lossy(d) == "motion");
    if tail.contains("motion") || motion_class {
        return "motion";
    }
    "other"
}

/// `area_states(attrs)`.
pub fn area_states(attrs: &Value) -> Result<Option<Vec<String>>, PyErr> {
    let raw = get(attrs, "states")?;
    let Some(Value::List(raw)) = raw else {
        return Ok(None);
    };
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let word = lower(&py::strip(&text(item)));
        if !word.is_empty() && !out.contains(&word) {
            out.push(word);
        }
    }
    Ok(Some(out))
}

pub fn mark_own_speaker(row: &mut Value, spec: &Value) -> Result<(), PyErr> {
    let player = matches!(get(spec, "kind")?, Some(Value::Str(k)) if lossy(k) == "media_player");
    if player && is_true(get(spec, "vulpine_speaker")?) {
        set(row, "own_speaker", Value::Bool(true));
    }
    Ok(())
}

/// `int(x)` of a number, with Python's errors for NaN and infinity.
pub fn int_of_number(value: &Value) -> Result<i64, PyErr> {
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Int(d) => Ok(d.parse::<i64>().unwrap_or(if d.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        })),
        Value::Float(x) if x.is_nan() => {
            Err(py::value_error("cannot convert float NaN to integer"))
        }
        Value::Float(x) if x.is_infinite() => Err(PyErr::new(
            "OverflowError",
            "cannot convert float infinity to integer",
        )),
        Value::Float(x) => Ok(x.trunc() as i64),
        _ => Err(py::type_error("int() argument must be a string")),
    }
}

fn state_text(value: &Value) -> String {
    text(value)
}

/// `reduce(subject, spec, old, new)`.
pub fn reduce(
    subject: &str,
    spec: &Value,
    old: Option<&Value>,
    new: &Value,
) -> Result<Option<Value>, PyErr> {
    let new_state = match get(new, "state")? {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v.clone(),
    };
    let old_d = or_dict(old);
    let old_state = getv(&old_d, "state")?;
    let attrs = or_dict(get(new, "attributes")?);
    let kind = match get(spec, "kind")? {
        None => "other".to_string(),
        Some(v) => text(v),
    };
    let states = if kind == "occupancy" {
        area_states(&attrs)?
    } else {
        None
    };
    if py::py_eq(&old_state, &new_state) {
        let same = match &states {
            None => true,
            Some(now) => {
                let old_attrs = or_dict(get(&old_d, "attributes")?);
                let before = area_states(&old_attrs)?.unwrap_or_default();
                let a: std::collections::BTreeSet<&String> = now.iter().collect();
                let b: std::collections::BTreeSet<&String> = before.iter().collect();
                a == b
            }
        };
        if same {
            return Ok(None);
        }
    }
    let new_text = state_text(&new_state);
    let mut row = dict(vec![
        ("type", s("event")),
        ("subject", s(subject)),
        ("kind", s(&kind)),
        ("state", s(&new_text)),
    ]);
    if let Some(room) = get(spec, "room")? {
        if room.truthy() {
            set(&mut row, "room", room.clone());
        }
    }
    mark_own_speaker(&mut row, spec)?;
    let old_opt = (old_state != Value::Null).then_some(&old_state);
    match kind.as_str() {
        "media_player" => {
            set(&mut row, "from", s(media_state_v(old_opt)));
            set(&mut row, "to", s(media_state_v(Some(&new_state))));
            if let Some(v) = get(&attrs, "volume_level")? {
                if is_number(Some(v)) {
                    set(&mut row, "volume", Value::Float(py::as_f64(v)));
                }
            }
            if let Some(t) = get(&attrs, "media_title")? {
                if t.truthy() {
                    set(&mut row, "title", s(&text(t)));
                }
            }
        }
        "light" => {
            set(
                &mut row,
                "on",
                Value::Bool(new_text == "on" && is_str(&new_state)),
            );
            if let Some(b) = get(&attrs, "brightness")? {
                if is_number(Some(b)) {
                    let n = int_of_number(b)?.clamp(0, 255);
                    set(&mut row, "brightness", int(n));
                }
            }
        }
        "switch" => {
            set(
                &mut row,
                "on",
                Value::Bool(new_text == "on" && is_str(&new_state)),
            );
        }
        "scene" => return Ok(None),
        "occupancy" => {
            set(
                &mut row,
                "occupant",
                py::get_or(spec, "occupant", s("other"))?,
            );
            set(
                &mut row,
                "occupied",
                Value::Bool(new_text == "on" && is_str(&new_state)),
            );
            if let Some(st) = states {
                set(&mut row, "states", py::list_s(&st));
            }
        }
        "person" => {
            set(
                &mut row,
                "home",
                Value::Bool(new_text == "home" && is_str(&new_state)),
            );
            set(&mut row, "zone", s(&new_text));
        }
        "camera" => {
            let old_s = old_opt.map(state_text);
            return camera_row(
                subject,
                spec,
                old_s.as_deref(),
                old_opt.is_none(),
                &new_text,
                &attrs,
            );
        }
        _ => {
            if kind == "lock" {
                set(&mut row, "kind", s("other"));
            }
            let from = match old_opt {
                None => String::new(),
                Some(v) => state_text(v),
            };
            set(&mut row, "from", s(&from));
            set(&mut row, "to", s(&new_text));
        }
    }
    Ok(Some(row))
}

fn is_str(v: &Value) -> bool {
    matches!(v, Value::Str(_))
}

/// `camera_row(subject, spec, old_state, new_state, attrs)`; `old_none` is `old_state is None`.
pub fn camera_row(
    subject: &str,
    spec: &Value,
    old_state: Option<&str>,
    old_none: bool,
    new_state: &str,
    attrs: &Value,
) -> Result<Option<Value>, PyErr> {
    let entity = match get(spec, "entity")? {
        None => String::new(),
        Some(v) => text(v),
    };
    let (domain, tail) = match entity.split_once('.') {
        Some((d, t)) => (d.to_string(), t.to_string()),
        None => (entity.clone(), String::new()),
    };
    let label = match get(spec, "event")? {
        Some(v) if v.truthy() => text(v),
        _ => match get(attrs, "event_type")? {
            Some(v) if v.truthy() => text(v),
            _ => ["ding", "motion"]
                .iter()
                .find(|w| tail.contains(*w))
                .map_or("event".to_string(), |w| w.to_string()),
        },
    };
    let phase = if domain == "event" {
        if old_none
            || old_state == Some("unavailable")
            || matches!(new_state, "unavailable" | "unknown")
        {
            return Ok(None);
        }
        "new"
    } else if new_state == "on" {
        "new"
    } else if new_state == "off" {
        "end"
    } else {
        return Ok(None);
    };
    let camera = match get(spec, "camera")? {
        Some(v) if v.truthy() => text(v),
        _ => subject.split('/').next().unwrap_or("").to_string(),
    };
    let mut row = dict(vec![
        ("type", s("event")),
        ("subject", s(subject)),
        ("kind", s("camera")),
        ("state", s(&label)),
        ("camera", s(&camera)),
        ("label", s(&label)),
        ("phase", s(phase)),
    ]);
    for key in ["room", "place"] {
        if let Some(v) = get(spec, key)? {
            if v.truthy() {
                set(&mut row, key, v.clone());
            }
        }
    }
    if is_false(get(spec, "announce")?) {
        set(&mut row, "announce", Value::Bool(false));
    }
    Ok(Some(row))
}

// ---------------------------------------------------------------- the map

/// `str(Path(text))`: repeated slashes collapsed (a leading pair kept), `.` parts and a trailing slash dropped.
pub fn pure_path(text: &str) -> String {
    if text.is_empty() {
        return ".".to_string();
    }
    let lead = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = text
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let joined = format!("{lead}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// `path.with_name(name)`.
pub fn with_name(path: &str, name: &str) -> String {
    match path.rfind('/') {
        Some(at) => format!("{}/{name}", &path[..at]),
        None => name.to_string(),
    }
}

/// `Path(path).read_text()`: UTF-8 (strict), universal newlines.
pub fn read_text(path: &str) -> Result<Vec<u32>, PyErr> {
    let bytes = crate::guard::read_regular_bounded(path, crate::guard::MAX_FILE_BYTES)
        .map_err(|e| crate::net::file_err(&e, path))?;
    let decoded = pyjson::decode_utf8(&bytes).map_err(|m| PyErr::new("UnicodeDecodeError", m))?;
    Ok(pyjson::universal_newlines(&decoded))
}

fn exit_json(error: String) -> PyErr {
    let row = dict(vec![("ok", Value::Bool(false)), ("error", s(&error))]);
    py::system_exit(pyjson::dumps(&row, None))
}

/// `KINDS` as Python prints the tuple.
fn kinds_repr() -> String {
    format!(
        "({})",
        KINDS
            .iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `load_map(path)`.
pub fn load_map(ctx: &mut Ctx, path: &str) -> Result<Value, PyErr> {
    if std::fs::metadata(path).is_err() {
        return Err(exit_json(format!(
            "home map missing: {path} (run `homectl init`)"
        )));
    }
    let mut data = py::loads(&read_text(path)?)?;
    if !matches!(data, Value::Dict(_)) {
        return Err(py::attr_error(&data, "setdefault"));
    }
    if data.get("upstream").is_none() {
        set(&mut data, "upstream", Value::Dict(Vec::new()));
    }
    if data.get("subjects").is_none() {
        set(&mut data, "subjects", Value::Dict(Vec::new()));
    }
    let subjects = items(data.get("subjects").unwrap_or(&Value::Null))?;
    for (key, spec) in &subjects {
        let subject = lossy(key);
        if !py::is_subject_key(&subject) {
            return Err(exit_json(format!(
                "subject {} must be <room>/<thing> in lowercase kebab",
                pyjson::repr_str(key)
            )));
        }
        let kind = py::get_or(spec, "kind", s("other"))?;
        let known = matches!(&kind, Value::Str(k) if KINDS.contains(&lossy(k).as_str()));
        if !known {
            let shown = get(spec, "kind")?.map_or("None".to_string(), pyjson::repr);
            return Err(exit_json(format!(
                "subject {}: kind {shown} not in {}",
                pyjson::repr_str(key),
                kinds_repr()
            )));
        }
        if !get(spec, "entity")?.is_some_and(Value::truthy) {
            return Err(exit_json(format!(
                "subject {}: no upstream entity",
                pyjson::repr_str(key)
            )));
        }
    }
    if let Some(error) = check_zones(data.get("zones"))? {
        return Err(exit_json(error));
    }
    merge_aliases(ctx, &mut data, &with_name(path, ALIAS_FILE_NAME))?;
    Ok(data)
}

/// `check_zones(zones)`.
pub fn check_zones(zones: Option<&Value>) -> Result<Option<String>, PyErr> {
    let zones = match zones {
        None | Some(Value::Null) => return Ok(None),
        Some(z) => z,
    };
    let Value::Dict(entries) = zones else {
        return Ok(Some("zones must be an object of zone -> rooms".to_string()));
    };
    for (name, spec) in entries {
        let name_s = lossy(name);
        if !py::is_kebab(&name_s) {
            return Ok(Some(format!(
                "zone {} must be lowercase kebab",
                pyjson::repr_str(name)
            )));
        }
        let (rooms, aliases) = match spec {
            Value::Dict(_) => (
                spec.get("rooms").cloned().unwrap_or(Value::Null),
                spec.get("aliases")
                    .cloned()
                    .unwrap_or(Value::List(Vec::new())),
            ),
            other => (other.clone(), Value::List(Vec::new())),
        };
        let rooms_ok = match &rooms {
            Value::List(list) => list
                .iter()
                .all(|r| matches!(r, Value::Str(t) if py::is_kebab(&lossy(t)))),
            _ => false,
        };
        if !rooms_ok {
            return Ok(Some(format!(
                "zone {}: rooms must be a list of lowercase kebab rooms",
                pyjson::repr_str(name)
            )));
        }
        let aliases_ok = match &aliases {
            Value::List(list) => list.iter().all(|a| matches!(a, Value::Str(_))),
            _ => false,
        };
        if !aliases_ok {
            return Ok(Some(format!(
                "zone {}: aliases must be a list of words",
                pyjson::repr_str(name)
            )));
        }
    }
    Ok(None)
}

/// `zones_in(home)`: every word naming a zone -> its rooms.
pub fn zones_in(home: &Value) -> Result<Vec<(String, Vec<String>)>, PyErr> {
    let zones = or_dict(home.get("zones"));
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (name, spec) in items(&zones)? {
        let (rooms, aliases) = match &spec {
            Value::Dict(_) => (
                spec.get("rooms").cloned().unwrap_or(Value::Null),
                spec.get("aliases")
                    .cloned()
                    .unwrap_or(Value::List(Vec::new())),
            ),
            other => (other.clone(), Value::List(Vec::new())),
        };
        let rooms: Vec<String> = if rooms.truthy() {
            iter(&rooms)?.iter().map(text).collect()
        } else {
            Vec::new()
        };
        let mut words = vec![lossy(&name)];
        words.extend(iter(&aliases)?.iter().map(text));
        for word in words {
            let key = py::slug(&word);
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = rooms.clone(),
                None => out.push((key, rooms.clone())),
            }
        }
    }
    Ok(out)
}

/// `alias_key(text)`: lowercase words, filler dropped.
pub fn alias_key(raw: &str) -> String {
    py::split_not(&lower(raw), "'")
        .into_iter()
        .filter(|w| !w.is_empty() && !FILLER_WORDS.contains(&w.as_str()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `merge_aliases(home, path)`.
pub fn merge_aliases(_ctx: &mut Ctx, home: &mut Value, path: &str) -> Result<(), PyErr> {
    if std::fs::metadata(path).is_err() {
        return Ok(());
    }
    let table = match read_text(path).and_then(|t| py::loads(&t)) {
        Ok(Value::Dict(d)) => {
            let v = Value::Dict(d);
            or_dict(v.get("aliases"))
        }
        Ok(_) => return Ok(()),
        Err(e) if e.is_oserror() || e.is_value_error() => return Ok(()),
        Err(e) => return Err(e),
    };
    let entries = items(&table)?;
    let Some(Value::Dict(subjects)) = (match home {
        Value::Dict(items) => items
            .iter_mut()
            .find(|(k, _)| *k == str_of("subjects"))
            .map(|(_, v)| v),
        _ => None,
    }) else {
        return Ok(());
    };
    for (subject, names) in entries {
        let Some((_, spec)) = subjects.iter_mut().find(|(k, _)| *k == subject) else {
            continue;
        };
        let Value::List(names) = names else {
            continue;
        };
        let current = spec.get("aliases").cloned().unwrap_or(Value::Null);
        let mut merged: Vec<Value> = if current.truthy() {
            iter(&current)?
        } else {
            Vec::new()
        };
        let before = merged.clone();
        for n in names {
            if matches!(n, Value::Str(_)) && !before.iter().any(|m| py::py_eq(m, &n)) {
                merged.push(n);
            }
        }
        set(spec, "aliases", Value::List(merged));
    }
    Ok(())
}

/// The map's subjects in order: (subject, spec).
pub fn subjects(home: &Value) -> Vec<(String, Value)> {
    match home.get("subjects") {
        Some(Value::Dict(items)) => items.iter().map(|(k, v)| (lossy(k), v.clone())).collect(),
        _ => Vec::new(),
    }
}

/// `home["subjects"].get(subject)`.
pub fn subject_spec(home: &Value, subject: &str) -> Option<Value> {
    home.get("subjects").and_then(|s| s.get(subject)).cloned()
}

/// `by_entity(home)`: entity -> (subject, spec), a repeated entity keeping its first position and last value.
pub fn by_entity(home: &Value) -> Vec<(String, (String, Value))> {
    let mut out: Vec<(String, (String, Value))> = Vec::new();
    for (subject, spec) in subjects(home) {
        let entity = spec.get("entity").map(text).unwrap_or_default();
        match out.iter_mut().find(|(e, _)| *e == entity) {
            Some(slot) => slot.1 = (subject, spec),
            None => out.push((entity, (subject, spec))),
        }
    }
    out
}

/// `place_entity(entity, registry)`.
pub struct Place {
    pub area: Option<Value>,
    pub device: Option<Value>,
    pub original: Option<Value>,
    pub settings: bool,
}

pub fn place_entity(entity: &str, registry: &Value) -> Result<Place, PyErr> {
    let entities = or_dict(get(registry, "entities")?);
    let row = or_dict(get(&entities, entity)?);
    let devices = or_dict(get(registry, "devices")?);
    let device_id = match get(&row, "device_id")? {
        Some(v) if v.truthy() => text(v),
        _ => String::new(),
    };
    let device = or_dict(get(&devices, &device_id)?);
    let area_id = match get(&row, "area_id")? {
        Some(v) if v.truthy() => Some(v.clone()),
        _ => match get(&device, "area_id")? {
            Some(v) if v.truthy() => Some(v.clone()),
            _ => None,
        },
    };
    let areas = or_dict(get(registry, "areas")?);
    let area = match area_id {
        Some(id) => get(&areas, &text(&id))?
            .cloned()
            .filter(|v| *v != Value::Null),
        None => None,
    };
    let first_truthy = |keys: &[&str], from: &Value| -> Result<Option<Value>, PyErr> {
        for k in keys {
            if let Some(v) = get(from, k)? {
                if v.truthy() {
                    return Ok(Some(v.clone()));
                }
            }
        }
        Ok(None)
    };
    Ok(Place {
        area,
        device: first_truthy(&["name_by_user", "name"], &device)?,
        original: first_truthy(&["original_name"], &row)?,
        settings: get(&row, "entity_category")?.is_some_and(Value::truthy),
    })
}

/// `seed_rows(home, states)`.
pub fn seed_rows(home: &Value, states: &[Value]) -> Result<Vec<Value>, PyErr> {
    let mapped = by_entity(home);
    let mut rows = Vec::new();
    for state in states {
        let entity = py::get_or(state, "entity_id", s(""))?;
        let entity = text(&entity);
        let Some((_, (subject, spec))) = mapped.iter().find(|(e, _)| *e == entity) else {
            continue;
        };
        if matches!(get(state, "state")?, None | Some(Value::Null)) {
            continue;
        }
        let kind = py::get_or(spec, "kind", s("other"))?;
        if matches!(&kind, Value::Str(k) if matches!(lossy(k).as_str(), "scene" | "camera")) {
            continue;
        }
        let mut row = dict(vec![
            ("type", s("state")),
            ("subject", s(subject)),
            ("kind", kind.clone()),
            ("state", s(&text(py::index(state, "state")?))),
        ]);
        if let Some(room) = get(spec, "room")? {
            if room.truthy() {
                set(&mut row, "room", room.clone());
            }
        }
        mark_own_speaker(&mut row, spec)?;
        if matches!(&kind, Value::Str(k) if lossy(k) == "occupancy") {
            let attrs = or_dict(get(state, "attributes")?);
            if let Some(st) = area_states(&attrs)? {
                set(&mut row, "states", py::list_s(&st));
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

/// `change_rows(home, entity, old, new)`.
pub fn change_rows(
    home: &Value,
    entity: &str,
    old: Option<&Value>,
    new: &Value,
) -> Result<Option<Value>, PyErr> {
    let mapped = by_entity(home);
    let Some((_, (subject, spec))) = mapped.iter().find(|(e, _)| e == entity) else {
        return Ok(None);
    };
    Ok(Some(match reduce(subject, spec, old, new)? {
        Some(row) => row,
        None => dict(vec![("type", s("churn")), ("subject", s(subject))]),
    }))
}

/// `repr` of a Python string, for messages.
pub fn r(text: &str) -> String {
    repr(text)
}

#[cfg(test)]
#[path = "home_tests.rs"]
mod tests;
