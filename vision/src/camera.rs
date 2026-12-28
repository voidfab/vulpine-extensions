//! The env file, the camera map (`home.json`'s `frigate.cameras` and `ring.cameras`) and the camera rows, the
//! camera a request names (by its spoken number too) and a Ring device's cached event frame
//! (homectl keeps the latest motion or doorbell snapshot; a Ring device is never opened live).

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

use vulpine_home::net::{file_err, PyErr};
use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::text::{age_words, camera_number, place_words};
use crate::{expanduser, field, s, vstr, Py};

/// `RING_FRAME_MAX_BYTES`.
pub const RING_FRAME_MAX_BYTES: usize = 2 * 1024 * 1024;
const RING_META_MAX_BYTES: usize = 64 * 1024;
const CONFIG_FILE_MAX_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn read_bounded(path: &str, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > limit as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(limit as u64) as usize);
    file.take(limit as u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(buf)
}

/// The env file's values with the six process variables on top (`read_env`).
pub struct Env(Vec<(String, String)>);

impl Env {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn get_or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).unwrap_or(default)
    }
}

/// `Path.read_text()` (UTF-8 under PYTHONUTF8): an OSError names the path; a bad byte is a UnicodeDecodeError.
fn read_optional_text(path: &str) -> Py<Option<Vec<u32>>> {
    let bytes = match read_bounded(path, CONFIG_FILE_MAX_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(file_err(&e, path)),
    };
    pyjson::decode_utf8(&bytes)
        .map(Some)
        .map_err(|m| PyErr::new("UnicodeDecodeError", m))
}

/// `str.splitlines()`.
fn splitlines(text: &[u32]) -> Vec<&[u32]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut k = 0;
    while k < text.len() {
        let c = text[k];
        let brk = matches!(
            c,
            0x0A | 0x0B | 0x0C | 0x0D | 0x1C | 0x1D | 0x1E | 0x85 | 0x2028 | 0x2029
        );
        if brk {
            out.push(&text[start..k]);
            if c == 0x0D && text.get(k + 1) == Some(&0x0A) {
                k += 1;
            }
            start = k + 1;
        }
        k += 1;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `read_env(path)`.
pub fn read_env(path: &str) -> Py<Env> {
    let file = expanduser(path);
    let mut values: Vec<(String, String)> = Vec::new();
    if let Some(text) = read_optional_text(&file)? {
        for raw in splitlines(&text) {
            let line = pyjson::py_strip_cp(raw);
            let eq = u32::from('=');
            if line.is_empty() || line[0] == u32::from('#') || !line.contains(&eq) {
                continue;
            }
            let at = line.iter().position(|c| *c == eq).unwrap_or(0);
            let key = pyjson::lossy(pyjson::py_strip_cp(&line[..at]));
            let value = pyjson::py_strip_cp(&line[at + 1..]);
            let quote = u32::from('"');
            let start = value
                .iter()
                .position(|c| *c != quote)
                .unwrap_or(value.len());
            let end = value
                .iter()
                .rposition(|c| *c != quote)
                .map_or(start, |e| e + 1);
            values.push((key, pyjson::lossy(&value[start..end.max(start)])));
        }
    }
    for key in [
        "FRIGATE_URL",
        "FRIGATE_USER",
        "FRIGATE_PASSWORD",
        "VISION_URL",
        "VISION_MODEL",
        "VISION_API_KEY",
    ] {
        if let Some(value) = crate::env_var(key) {
            values.push((key.to_string(), value));
        }
    }
    Ok(Env(values))
}

/// `load_map(path)`: `{}` when the file is missing or not JSON.
pub fn load_map(path: &str) -> Py<Value> {
    let file = expanduser(path);
    let bytes = match read_bounded(&file, CONFIG_FILE_MAX_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Dict(Vec::new())),
        Err(e) => return Err(file_err(&e, &file)),
    };
    let Ok(text) = pyjson::decode_utf8(&bytes) else {
        return Ok(Value::Dict(Vec::new()));
    };
    Ok(pyjson::loads(&text).unwrap_or(Value::Dict(Vec::new())))
}

/// `RING_SUBJECT.fullmatch(text)`: `[a-z0-9][a-z0-9-]{0,62}`.
pub fn is_ring_subject(text: &str) -> bool {
    let b = text.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `map_number(spec)`: the map's whole `number` from 1 to 999, else the N of a `camera-N` subject.
pub fn map_number(number: &Value, subject: &Value) -> Value {
    if let Value::Int(digits) = number {
        let n = digits.parse::<i64>().unwrap_or(0);
        return if 0 < n && n < 1000 {
            Value::Int(n.to_string())
        } else {
            Value::Null
        };
    }
    let text = if subject.truthy() {
        vstr(subject)
    } else {
        String::new()
    };
    let Some(digits) = text.strip_prefix("camera-") else {
        return Value::Null;
    };
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Value::Null;
    }
    let n: i64 = digits.parse().unwrap_or(0);
    if n == 0 {
        Value::Null
    } else {
        Value::Int(n.to_string())
    }
}

/// `x.items()` / `x.values()` on a map value, with the AttributeError a non-dict raises.
fn entries<'a>(value: &'a Value, method: &str) -> Py<&'a [(Vec<u32>, Value)]> {
    match value {
        Value::Dict(items) => Ok(items),
        other => Err(py::attr_error(other, method)),
    }
}

/// `camera_rows(home_map)`: Frigate's cameras first, then Ring's.
pub fn camera_rows(home_map: &Value) -> Py<Vec<Value>> {
    let frigate = py::or_dict(py::get(home_map, "frigate")?);
    let cameras = py::or_dict(py::get(&frigate, "cameras")?);
    let mut rows = Vec::new();
    for (camera, spec) in entries(&cameras, "items")? {
        if !matches!(spec, Value::Dict(_)) {
            continue;
        }
        rows.push(py::dict(vec![
            ("camera", Value::Str(camera.clone())),
            ("subject", field(spec, "subject")),
            ("place", field(spec, "place")),
            ("label", field(spec, "label")),
            ("room", field(spec, "room")),
            ("source", s("frigate")),
            (
                "number",
                map_number(&field(spec, "number"), &field(spec, "subject")),
            ),
            ("live", Value::Bool(true)),
        ]));
    }
    let ring = py::or_dict(py::get(home_map, "ring")?);
    let enabled = match &ring {
        Value::Dict(_) => ring.get("enabled").is_none_or(Value::truthy),
        _ => false,
    };
    if enabled {
        let ring_cameras = py::or_dict(ring.get("cameras"));
        for (_, spec) in entries(&ring_cameras, "values")? {
            if !matches!(spec, Value::Dict(_)) {
                continue;
            }
            let subject_value = field(spec, "subject");
            let subject = if subject_value.truthy() {
                vstr(&subject_value)
            } else {
                String::new()
            };
            if !is_ring_subject(&subject) {
                continue;
            }
            rows.push(py::dict(vec![
                ("camera", s(&subject)),
                ("subject", s(&subject)),
                ("place", field(spec, "place")),
                ("label", field(spec, "label")),
                ("room", field(spec, "room")),
                ("source", s("ring")),
                ("number", map_number(&field(spec, "number"), &Value::Null)),
                ("live", Value::Bool(false)),
            ]));
        }
    }
    Ok(rows)
}

/// `ring_frames_dir(home_map)`: where homectl keeps the latest Ring event frame per camera.
pub fn ring_frames_dir(home_map: &Value, default: &str) -> Py<String> {
    let ring = py::or_dict(py::get(home_map, "ring")?);
    let dir = py::get(&ring, "frames_dir")?.filter(|v| v.truthy());
    match dir {
        None => Ok(expanduser(default)),
        Some(Value::Str(text)) => Ok(expanduser(&pyjson::lossy(text))),
        Some(other) => Err(PyErr::new(
            "TypeError",
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                other.type_name()
            ),
        )),
    }
}

/// `place_of(row)`: the place, else the room with its dashes as spaces.
pub fn place_of(row: &Value) -> Value {
    let place = field(row, "place");
    if place.truthy() {
        return place;
    }
    let room = field(row, "room");
    if room.truthy() {
        return s(&vstr(&room).replace('-', " "));
    }
    Value::Null
}

/// A camera a request picked: its row and, when it is one of the map's, its index.
pub struct Picked {
    pub index: Option<usize>,
    pub row: Value,
}

fn lower_str(value: &Value) -> String {
    if value.truthy() {
        py::lower(&vstr(value))
    } else {
        String::new()
    }
}

/// The lower-case words of a name: `/`, `-`, `_`, `'` and punctuation split them, `camera`, `cam`, `cameras` and a
/// possessive `s` after an apostrophe are dropped.
fn loose_words(text: &str) -> Vec<String> {
    let lowered = py::lower(&py::strip(text));
    let cleaned: String = lowered
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned
        .split_whitespace()
        .filter(|w| !matches!(*w, "the" | "camera" | "cameras" | "cam" | "s"))
        .map(str::to_string)
        .collect()
}

/// The first row whose place, room or label carries every word of `asked` (words glued together count:
/// "livingroom"), when all the rows that do watch the same place; else None.
fn loose_place(rows: &[Value], asked: &str) -> Option<usize> {
    let words = loose_words(asked);
    if words.is_empty() {
        return None;
    }
    let glued: String = words.concat();
    let mut found: Vec<(usize, String)> = Vec::new();
    for (k, row) in rows.iter().enumerate() {
        let place = loose_words(&lower_str(&field(row, "place")));
        let room = loose_words(&lower_str(&field(row, "room")));
        let label = loose_words(&lower_str(&field(row, "label")));
        let named = |names: &[String]| {
            !names.is_empty()
                && (words.iter().all(|w| names.contains(w)) || names.concat() == glued)
        };
        let key = if !place.is_empty() { &place } else { &room };
        if named(&place) || named(&room) || named(&label) {
            found.push((k, key.join(" ")));
        }
    }
    let first = found.first()?;
    found
        .iter()
        .all(|(_, key)| *key == first.1)
        .then_some(first.0)
}

/// `resolve_camera(rows, camera, place, subject)`.
pub fn resolve_camera(
    rows: &[Value],
    camera: Option<&str>,
    place: Option<&str>,
    subject: Option<&str>,
) -> Py<Option<Picked>> {
    let wanted_camera = py::lower(&py::strip(camera.unwrap_or("")));
    let wanted_place = place_words(place.unwrap_or(""));
    let wanted_subject = py::lower(&py::strip(subject.unwrap_or("")));
    let pick = |k: usize| {
        Ok(Some(Picked {
            index: Some(k),
            row: rows[k].clone(),
        }))
    };
    if !wanted_camera.is_empty() {
        if let Some(k) = rows
            .iter()
            .position(|r| py::lower(&vstr(&field(r, "camera"))) == wanted_camera)
        {
            return pick(k);
        }
    }
    if !wanted_subject.is_empty() {
        if let Some(k) = rows
            .iter()
            .position(|r| lower_str(&field(r, "subject")) == wanted_subject)
        {
            return pick(k);
        }
    }
    for asked in [camera, subject, place] {
        if let Some(number) = camera_number(asked)? {
            let numbered: Vec<usize> = (0..rows.len())
                .filter(|k| field(&rows[*k], "number") == Value::Int(number.to_string()))
                .collect();
            return if numbered.len() == 1 {
                pick(numbered[0])
            } else {
                Ok(None)
            };
        }
    }
    if !wanted_place.is_empty() {
        for (k, row) in rows.iter().enumerate() {
            let place = lower_str(&field(row, "place")).replace('-', " ");
            let room = lower_str(&field(row, "room")).replace('-', " ");
            if wanted_place == place || wanted_place == room {
                return pick(k);
            }
        }
    }
    // A name the brain writes loosely ("livingroom", "kitchen cam", "living room/camera", "the den's camera")
    // still finds the place when every word is the place's, the room's or the label's, and every row it finds
    // watches the same place.
    for asked in [place, camera, subject] {
        if let Some(k) = loose_place(rows, asked.unwrap_or("")) {
            return pick(k);
        }
    }
    if wanted_camera.is_empty() && wanted_place.is_empty() && wanted_subject.is_empty() {
        return if rows.len() == 1 { pick(0) } else { Ok(None) };
    }
    if !wanted_camera.is_empty() && rows.is_empty() {
        // No map at all: trust the caller's vendor name.
        return Ok(Some(Picked {
            index: None,
            row: py::dict(vec![
                ("camera", crate::opt(camera)),
                ("subject", Value::Null),
                ("place", Value::Null),
                ("label", Value::Null),
                ("room", Value::Null),
            ]),
        }));
    }
    Ok(None)
}

/// A Ring device's cached frame: its JPEG bytes and `{source, event, age_s, when}`.
pub struct RingFrame {
    pub jpeg: Vec<u8>,
    pub event: String,
    pub age: i64,
    pub stamp: f64,
}

impl RingFrame {
    pub fn facts(&self) -> Value {
        py::dict(vec![
            ("source", s("ring_event")),
            ("event", s(&self.event)),
            ("age_s", Value::Int(self.age.to_string())),
            ("when", s(&age_words(self.age))),
        ])
    }

    /// `RING_EVENT_WORDS[event]`.
    pub fn happened(&self) -> &'static str {
        match self.event.as_str() {
            "ding" => "doorbell press",
            // The Admin's refresh (`homectl ring-snapshot` presses the camera's snapshot button).
            "on-demand" => "refresh",
            _ => "motion",
        }
    }
}

/// `ring_frame(ring_dir, subject, now)`: `None` when there is none or the files are not what homectl writes.
pub fn ring_frame(ring_dir: &str, subject: &str, now: f64) -> Option<RingFrame> {
    if !now.is_finite() || !is_ring_subject(subject) {
        return None;
    }
    let meta_path = crate::path_join(ring_dir, &format!("{subject}.json"));
    let meta_bytes = read_bounded(&meta_path, RING_META_MAX_BYTES).ok()?;
    let meta_text = pyjson::decode_utf8(&meta_bytes).ok()?;
    let meta = pyjson::loads(&meta_text).ok()?;
    let jpeg_path = crate::path_join(ring_dir, &format!("{subject}.jpg"));
    let jpeg = read_bounded(&jpeg_path, RING_FRAME_MAX_BYTES).ok()?;
    let event = match meta.get("event") {
        Some(Value::Str(e))
            if *e == str_of("motion") || *e == str_of("ding") || *e == str_of("on-demand") =>
        {
            pyjson::lossy(e)
        }
        _ => return None,
    };
    let stamp = match meta.get("timestamp") {
        Some(Value::Int(digits)) => digits.parse::<f64>().ok()?,
        Some(Value::Float(x)) => *x,
        _ => return None,
    };
    if !stamp.is_finite() {
        return None;
    }
    if jpeg.len() > RING_FRAME_MAX_BYTES || !jpeg.starts_with(b"\xff\xd8\xff") {
        return None;
    }
    let age = ((now - stamp).trunc() as i64).max(0);
    Some(RingFrame {
        jpeg,
        event,
        age,
        stamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vulpine_helper_support::best_effort;

    #[test]
    fn subjects_and_numbers_follow_the_map() {
        assert!(
            is_ring_subject("front-door") && !is_ring_subject("Front") && !is_ring_subject("-x")
        );
        assert_eq!(
            map_number(&Value::Int("3".into()), &Value::Null),
            Value::Int("3".into())
        );
        assert_eq!(
            map_number(&Value::Int("1000".into()), &s("camera-4")),
            Value::Null
        );
        assert_eq!(
            map_number(&Value::Bool(true), &s("camera-007")),
            Value::Int("7".into())
        );
        assert_eq!(map_number(&Value::Null, &s("camera-0")), Value::Null);
    }

    #[test]
    fn a_refreshs_on_demand_frame_is_read_like_an_events() {
        // The cache's `on-demand` frame (the Admin's refresh) is a frame; `interval` is still not.
        let dir = std::env::temp_dir().join(format!("vulpine-vision-ring-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("front-door.jpg"), b"\xff\xd8\xff\xe0rest").unwrap();
        let ring = dir.to_string_lossy().into_owned();
        for (event, words) in [("on-demand", Some("refresh")), ("interval", None)] {
            std::fs::write(
                dir.join("front-door.json"),
                format!(r#"{{"event": "{event}", "timestamp": 100}}"#),
            )
            .unwrap();
            let frame = ring_frame(&ring, "front-door", 160.0);
            assert_eq!(frame.as_ref().map(RingFrame::happened), words, "{event}");
        }
        best_effort::remove_dir_all(&dir);
    }

    #[test]
    fn lines_split_like_python() {
        let text = str_of("a\r\nb\rc\u{2028}d");
        assert_eq!(splitlines(&text).len(), 4);
    }

    #[test]
    fn read_bounded_rejects_symlinks_fifos_and_oversized_files() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "vulpine-vision-camera-hardening-{}",
            std::process::id()
        ));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("home.json");
        std::fs::write(&real, br#"{"frigate":{"cameras":{}}}"#).unwrap();
        let link = dir.join("link.json");
        symlink(&real, &link).unwrap();
        assert!(load_map(&link.to_string_lossy()).is_err());
        assert!(read_env(&link.to_string_lossy()).is_err());

        let fifo = dir.join("pipe.json");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: mkfifo with valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(read_bounded(&fifo.to_string_lossy(), 1024).is_err());

        let big = dir.join("big.bin");
        std::fs::write(&big, vec![b'x'; 65]).unwrap();
        assert!(read_bounded(&big.to_string_lossy(), 64).is_err());
        assert_eq!(read_bounded(&big.to_string_lossy(), 65).unwrap().len(), 65);

        best_effort::remove_dir_all(&dir);
    }
}
