//! vulpine-room: one interface for "make this room say / play something", whatever speaker the room has. The usage
//! lines and the receipts call the program `roomctl`. The comments say "the gateway" for the program that runs it.
//!
//!     roomctl list                                      rooms, drivers, entities
//!     roomctl probe --room office                       driver reachability + state
//!     roomctl speak --room living-room --text "Dinner is ready."
//!     roomctl play --room office --wav /path/clip.wav
//!     roomctl pause|resume --room kitchen               Home Assistant and UPnP rooms
//!     roomctl discover [--alexa]                        SSDP renderers / Echo candidates
//!
//! Every command prints one JSON receipt (pretty with `indent=1`, one line
//! with `ROOMCTL_COMPACT`), and `speak` / `play` / `pause` / `resume` append it
//! to `~/.local/state/vulpine/room-speaker/receipts.jsonl`. The rooms file is
//! `~/.config/vulpine/rooms.json` or `$VULPINE_ROOMS_FILE`; drivers: `ha`,
//! `alexa`, `upnp`, `sonos_clip`, `cli`. It replaced a Python
//! tool and keeps its behavior (an unknown room is a JSON line on stderr and
//! exit 1).
//!
//! v2 (`--format json --full-output`, envelope.rs): the same outcome as one
//! incur-shaped `{ok, data | error, meta}` envelope on stdout; v1 stays the
//! default, byte for byte.
//!
//! Hermetic mode, for tests: `VULPINE_ROOMCTL_FIXED_TIME_MS` freezes
//! the clock (`ts` reads it; the monotonic clock starts there and moves only
//! by roomctl's own sleeps and socket timeouts), `VULPINE_ROOMCTL_FIXED_TOKEN`
//! is every playback id and temp-file token, `VULPINE_ROOMCTL_SSDP_ADDR`
//! (`host:port`) is where `discover` sends its M-SEARCH.

mod ambience;
mod argparse;
mod best_effort;
mod byte_range;
use best_effort::Told;
mod calibrate; // `roomctl calibrate`, a room's clip levels heard and picked
mod clip_volume; // An announcement follows a louder speaker, capped in quiet hours, under the room's ceiling
mod discover; // `discover`, SSDP and Alexa
mod envelope;
mod help;
mod net;
pub(crate) use vulpine_pyjson::pyjson;
mod render; // The speech, a mood bank for an unlisted voice, tts_render_empty
mod render_once; // One render of a line for every room process that says it
mod render_verb; // `render --out`, the speech for a phone room
mod satellite; // Satellite bridge out-of-turn announcement driver
mod sonos_cmd; // Sonos websocket cmdId reply correlation
mod sonos_find; // A dead Sonos is told in a bounded dial, and looked for once by its name
mod sonos_state; // TV / music / idle when a clip loads
mod speak_stream; // A line plays from its first rendered block (Sonos, satellite, upnp)
mod speech_level; // The room speech lifted under -1 dBFS (`tts.gain_db`)

use std::io::Write;
use std::sync::{Mutex, OnceLock};

use argparse::{Args, Command};
use net::{py_round, PyErr};
use pyjson::{lossy, repr, repr_str, str_of, Value};
use vulpine_helper_support::roots::{dir_str, Root};

// ---------------------------------------------------------------- the clock, tokens, environment

struct Hermetic {
    fixed_time: Option<i64>,
    fixed_token: Option<String>,
    ssdp_target: Option<String>,
    /// The websocket port of a speaker the search found (a test's loopback fake is not on 1443).
    sonos_ws_port: Option<u16>,
}

static HERMETIC: OnceLock<Hermetic> = OnceLock::new();
static VIRTUAL_MS: Mutex<Option<f64>> = Mutex::new(None);

fn hermetic() -> &'static Hermetic {
    HERMETIC.get().expect("hermetic settings read at start")
}

fn env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// `time.monotonic() * 1000`, or the frozen clock.
pub fn now_ms() -> f64 {
    if let Some(v) = *VIRTUAL_MS.lock().expect("clock lock") {
        return v;
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime fills the timespec we own.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9) * 1000.0
}

/// `sleep(seconds)`: the frozen clock moves, the real one sleeps.
pub fn sleep(seconds: f64) {
    {
        let mut v = VIRTUAL_MS.lock().expect("clock lock");
        if let Some(ms) = v.as_mut() {
            *ms += seconds * 1000.0;
            return;
        }
    }
    if let Some(d) = byte_range::safe_duration(seconds) {
        std::thread::sleep(d);
    }
}

/// A socket timeout of `seconds` passed (moves the frozen clock only).
pub fn timed_out(seconds: f64) {
    if let Some(ms) = VIRTUAL_MS.lock().expect("clock lock").as_mut() {
        *ms += seconds * 1000.0;
    }
}

/// `time.strftime("%Y-%m-%dT%H:%M:%S%z")`, at the frozen time when set.
fn stamp() -> String {
    let t: libc::time_t = match hermetic().fixed_time {
        Some(ms) => (ms as f64 / 1000.0).floor() as libc::time_t,
        // SAFETY: time(NULL).
        None => unsafe { libc::time(std::ptr::null_mut()) },
    };
    // SAFETY: a libc struct of integers and raw pointers is valid with every byte zero.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 64];
    // SAFETY: localtime_r and strftime into buffers we own.
    let n = unsafe {
        libc::localtime_r(&t, &mut tm);
        libc::strftime(
            buf.as_mut_ptr().cast(),
            buf.len(),
            c"%Y-%m-%dT%H:%M:%S%z".as_ptr(),
            &tm,
        )
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

pub fn token_urlsafe(nbytes: usize) -> Result<String, PyErr> {
    match &hermetic().fixed_token {
        Some(t) => Ok(t.clone()),
        None => Ok(net::b64(&net::random_bytes(nbytes)?, true)),
    }
}

fn token_hex(nbytes: usize) -> Result<String, PyErr> {
    match &hermetic().fixed_token {
        Some(t) => Ok(t.clone()),
        None => Ok(net::random_bytes(nbytes)?
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()),
    }
}

// ---------------------------------------------------------------- Python's failures and values

/// Why a command stopped early: `SystemExit(text)` (the text on stderr,
/// exit 1) or an exception.
enum Fail {
    Exit(String),
    Py(PyErr),
}

impl From<PyErr> for Fail {
    fn from(e: PyErr) -> Self {
        Fail::Py(e)
    }
}

type R<T> = Result<T, Fail>;

fn err<T>(name: &str, msg: impl Into<String>) -> R<T> {
    Err(Fail::Py(PyErr::new(name, msg)))
}

fn type_name(v: &Value) -> &'static str {
    v.type_name()
}

fn no_attr(v: &Value, attr: &str) -> Fail {
    Fail::Py(PyErr::new(
        "AttributeError",
        format!("'{}' object has no attribute '{attr}'", type_name(v)),
    ))
}

fn s(text: &str) -> Value {
    Value::str(text)
}

fn obj(pairs: Vec<(&str, Value)>) -> Value {
    Value::Dict(pairs.into_iter().map(|(k, v)| (str_of(k), v)).collect())
}

/// `d[key] = item` (a new key goes last, an old key keeps its place).
fn set(d: &mut Value, key: &str, item: Value) {
    if let Value::Dict(items) = d {
        let key = str_of(key);
        match items.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = item,
            None => items.push((key, item)),
        }
    }
}

/// `d.update(other)`.
fn update(d: &mut Value, other: &Value) {
    if let Value::Dict(items) = other {
        for (k, v) in items {
            set(d, &lossy(k), v.clone());
        }
    }
}

/// `x.get(key)` (x must be a dict).
fn get(v: &Value, key: &str) -> R<Option<Value>> {
    match v {
        Value::Dict(_) => Ok(v.get(key).cloned()),
        other => Err(no_attr(other, "get")),
    }
}

/// `x.get(key, default)`.
fn get_or(v: &Value, key: &str, default: Value) -> R<Value> {
    Ok(get(v, key)?.unwrap_or(default))
}

/// `x[key]` on a dict (KeyError) or anything else (TypeError).
fn index(v: &Value, key: &str) -> R<Value> {
    match v {
        Value::Dict(_) => v
            .get(key)
            .cloned()
            .ok_or_else(|| Fail::Py(PyErr::new("KeyError", repr_str(&str_of(key))))),
        Value::Null => err("TypeError", "'NoneType' object is not subscriptable"),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) => err(
            "TypeError",
            format!("'{}' object is not subscriptable", type_name(v)),
        ),
        _ => err(
            "TypeError",
            format!(
                "{} indices must be integers or slices, not str",
                type_name(v)
            ),
        ),
    }
}

/// `str(x)` (an f-string field).
fn py_str(v: &Value) -> String {
    lossy(&pyjson::py_str(v))
}

/// Python equality of two decoded values (`1 == 1.0 == True`).
fn py_eq(a: &Value, b: &Value) -> bool {
    fn num(v: &Value) -> Option<f64> {
        match v {
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Value::Int(d) => d.parse::<f64>().ok(),
            Value::Float(x) => Some(*x),
            _ => None,
        }
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q))
        }
        (Value::Dict(x), Value::Dict(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.iter().any(|(k2, v2)| k == k2 && py_eq(v, v2)))
        }
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

fn hashable(v: &Value) -> R<()> {
    match v {
        Value::List(_) | Value::Dict(_) => {
            err("TypeError", format!("unhashable type: '{}'", type_name(v)))
        }
        _ => Ok(()),
    }
}

/// `item in container`.
fn py_contains(container: &Value, item: &Value) -> R<bool> {
    match container {
        Value::Dict(items) => {
            hashable(item)?;
            Ok(items
                .iter()
                .any(|(k, _)| py_eq(&Value::Str(k.clone()), item)))
        }
        Value::List(items) => Ok(items.iter().any(|x| py_eq(x, item))),
        Value::Str(hay) => match item {
            Value::Str(needle) => Ok(contains_cp(hay, needle)),
            other => err(
                "TypeError",
                format!(
                    "'in <string>' requires string as left operand, not {}",
                    type_name(other)
                ),
            ),
        },
        other => err(
            "TypeError",
            format!("argument of type '{}' is not iterable", type_name(other)),
        ),
    }
}

fn contains_cp(hay: &[u32], needle: &[u32]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// `int(x)` of a decoded value.
fn py_int_of(v: &Value) -> R<i64> {
    match v {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Int(d) => d
            .parse::<i64>()
            .or_else(|_| err("OverflowError", "Python int too large to convert to C long")),
        Value::Float(x) if x.is_nan() => err("ValueError", "cannot convert float NaN to integer"),
        Value::Float(x) if x.is_infinite() => {
            err("OverflowError", "cannot convert float infinity to integer")
        }
        Value::Float(x) => Ok(x.trunc() as i64),
        Value::Str(text) => match pyjson::py_int(text).and_then(|d| d.parse::<i64>().ok()) {
            Some(n) => Ok(n),
            None => err(
                "ValueError",
                format!("invalid literal for int() with base 10: {}", repr_str(text)),
            ),
        },
        other => err(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a number, not '{}'",
                type_name(other)
            ),
        ),
    }
}

/// `float(x)` of a decoded value.
fn py_float_of(v: &Value) -> R<f64> {
    match v {
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Int(d) => d
            .parse::<f64>()
            .or_else(|_| err("OverflowError", "int too large to convert to float")),
        Value::Float(x) => Ok(*x),
        Value::Str(text) => match argparse::py_float(&lossy(text)) {
            Some(x) => Ok(x),
            None => err(
                "ValueError",
                format!("could not convert string to float: {}", repr_str(text)),
            ),
        },
        other => err(
            "TypeError",
            format!(
                "float() argument must be a string or a number, not '{}'",
                type_name(other)
            ),
        ),
    }
}

/// A float as Python prints it in an f-string.
fn fstr_float(x: f64) -> String {
    pyjson::float_repr(x)
}

/// `str.lower()`.
fn lower(text: &str) -> String {
    text.to_lowercase()
}

/// `str.strip()`.
fn py_strip(text: &str) -> String {
    let cp = str_of(text);
    lossy(pyjson::py_strip_cp(&cp))
}

/// `str.splitlines()`.
fn splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `list(x)` for sorted(): a dict's keys, a list's items.
fn sorted_keys(v: &Value) -> Value {
    let mut keys: Vec<Vec<u32>> = match v {
        Value::Dict(items) => items.iter().map(|(k, _)| k.clone()).collect(),
        _ => Vec::new(),
    };
    keys.sort();
    Value::List(keys.into_iter().map(Value::Str).collect())
}

fn as_str(v: &Value) -> Option<String> {
    match v {
        Value::Str(t) => Some(lossy(t)),
        _ => None,
    }
}

// ---------------------------------------------------------------- paths

fn home() -> String {
    env("HOME").unwrap_or_default()
}

/// `str(pathlib.PurePosixPath(path))`.
fn pure_path(path: &str) -> String {
    let (root, rest) = if path.starts_with("//") && !path.starts_with("///") {
        ("//", &path[2..])
    } else if path.starts_with('/') {
        ("/", path.trim_start_matches('/'))
    } else {
        ("", path)
    };
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let joined = format!("{root}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn join(base: &str, rest: &str) -> String {
    pure_path(&format!("{base}/{rest}"))
}

fn parent(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    }
}

/// `Path(p).stem`.
fn stem(path: &str) -> String {
    let pure = pure_path(path);
    let name = pure.rsplit('/').next().unwrap_or("");
    let name = if name == "." { "" } else { name };
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

fn os_err_file(e: &std::io::Error, filename: &str) -> Fail {
    match e.raw_os_error() {
        Some(errno) => Fail::Py(PyErr::new(
            net::os_error_class(Some(errno)),
            format!(
                "[Errno {errno}] {}: {}",
                net::strerror(errno),
                repr_str(&str_of(filename))
            ),
        )),
        None => Fail::Py(PyErr::new("OSError", e.to_string())),
    }
}

fn mkdirs(path: &str) -> R<()> {
    std::fs::create_dir_all(path).map_err(|e| os_err_file(&e, path))
}

/// `Path(p).read_text()` (UTF-8, universal newlines).
fn read_text(path: &str) -> R<Vec<u32>> {
    let bytes = byte_range::read_regular_bounded(path, byte_range::MAX_FILE_BYTES, true)
        .map_err(|e| os_err_file(&e, path))?;
    let text =
        pyjson::decode_utf8(&bytes).map_err(|m| Fail::Py(PyErr::new("UnicodeDecodeError", m)))?;
    Ok(pyjson::universal_newlines(&text))
}

struct Paths {
    env_file: String,
    rooms_file: String,
    state_dir: String,
}

static PATHS: OnceLock<Paths> = OnceLock::new();

fn paths() -> &'static Paths {
    PATHS.get().expect("paths set at start")
}

// ---------------------------------------------------------------- the rooms file

const DEFAULT_ROOMS_JSON: &str = r##"{"tts": {"server": "http://127.0.0.1:28850", "voice": "default"}, "url_server": {"bind": "127.0.0.1", "port": 8861, "ttl_s": 60}, "aliases": {}, "targets": {}}"##;

fn default_rooms() -> Value {
    pyjson::loads(&str_of(DEFAULT_ROOMS_JSON)).expect("the default rooms parse")
}

fn exit_json(value: Value) -> Fail {
    Fail::Exit(pyjson::dumps(&value, None))
}

#[expect(clippy::disallowed_methods, reason = "worker thread; main is in join")]
fn load_env_file(path: &str) {
    let Ok(bytes) = byte_range::read_regular_bounded(path, byte_range::MAX_ENV_BYTES, false) else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    for line in splitlines(&text) {
        let line = py_strip(&line);
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((&line, ""));
        let key = py_strip(key);
        let value = py_strip(value).trim_matches('"').to_string();
        if std::env::var_os(&key).is_none() && !key.is_empty() && !key.contains('\0') {
            std::env::set_var(&key, value);
        }
    }
}

fn load_rooms() -> R<Value> {
    let path = &paths().rooms_file;
    if std::fs::metadata(path).is_err() {
        return Err(exit_json(obj(vec![
            ("ok", Value::Bool(false)),
            (
                "error",
                s(&format!("rooms file missing: {path} (run `roomctl init`)")),
            ),
        ])));
    }
    let text = read_text(path)?;
    let mut rooms = pyjson::loads(&text)
        .map_err(|m| Fail::Py(PyErr::in_module("json.decoder", "JSONDecodeError", m)))?;
    if !matches!(rooms, Value::Dict(_)) {
        return Err(no_attr(&rooms, "setdefault"));
    }
    let defaults = default_rooms();
    for (key, default) in [
        ("tts", defaults.get("tts").cloned().unwrap_or(Value::Null)),
        (
            "url_server",
            defaults.get("url_server").cloned().unwrap_or(Value::Null),
        ),
        ("aliases", Value::Dict(Vec::new())),
        ("targets", Value::Dict(Vec::new())),
    ] {
        if rooms.get(key).is_none() {
            set(&mut rooms, key, default);
        }
    }
    Ok(rooms)
}

const EXCLUDED_NAMES: [&str; 2] = ["garage_door", "garage-door"];
const GROUP_NAMES: [&str; 1] = ["everywhere"];

fn refusal_text(refused: &str, room: &str) -> String {
    match refused {
        "excluded" => format!("{room} is not a speaker; roomctl never drives it"),
        _ => format!("{room} is a speaker group; roomctl speaks to one room at a time"),
    }
}

/// `_target_names(room, target)`.
fn target_names(room: &Value, target: &Value) -> R<Vec<String>> {
    let mut out = Vec::new();
    for v in [
        Some(room.clone()),
        get(target, "entity")?,
        get(target, "notify")?,
        get(target, "label")?,
    ]
    .into_iter()
    .flatten()
    {
        if v.truthy() {
            out.push(lower(&py_str(&v)));
        }
    }
    Ok(out)
}

/// `room_refusal(room, target)`: `excluded`, `group` or None.
fn room_refusal(room: &Value, target: &Value) -> R<Option<&'static str>> {
    let names = target_names(room, target)?;
    if names
        .iter()
        .any(|n| EXCLUDED_NAMES.iter().any(|bad| n.contains(bad)))
    {
        return Ok(Some("excluded"));
    }
    if get(target, "group")?.is_some_and(|g| g.truthy())
        || names
            .iter()
            .any(|n| GROUP_NAMES.iter().any(|p| n.contains(p)))
    {
        return Ok(Some("group"));
    }
    Ok(None)
}

/// `resolve_room(rooms, name)`: the room key and its target.
fn resolve_room(rooms: &Value, name: &str) -> R<(String, Value)> {
    let key0 = lower(&py_strip(name)).replace('_', "-");
    let aliases_v = index(rooms, "aliases")?;
    let Value::Dict(alias_items) = &aliases_v else {
        return Err(no_attr(&aliases_v, "items"));
    };
    // {k.lower(): v}: a later key that lowers the same wins the value, the
    // first keeps its place
    let mut aliases: Vec<(String, Value)> = Vec::new();
    for (k, v) in alias_items {
        let lk = lower(&lossy(k));
        match aliases.iter_mut().find(|(x, _)| *x == lk) {
            Some(slot) => slot.1 = v.clone(),
            None => aliases.push((lk, v.clone())),
        }
    }
    let alias = |k: &str| aliases.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone());
    let mut key: Value = alias(&key0).unwrap_or_else(|| s(&key0));
    let targets = index(rooms, "targets")?;
    if !py_contains(&targets, &key)? {
        let Value::Str(k) = &key else {
            return Err(no_attr(&key, "replace"));
        };
        let key2 = lossy(k).replace(' ', "-");
        key = alias(&key2).unwrap_or_else(|| s(&key2));
    }
    let target = match &targets {
        Value::Dict(_) => {
            hashable(&key)?;
            match &key {
                Value::Str(k) => targets.get(&lossy(k)).cloned(),
                _ => None,
            }
        }
        other => return Err(no_attr(other, "get")),
    };
    let target = match target {
        Some(t) if !matches!(t, Value::Null) => t,
        _ => {
            return Err(exit_json(obj(vec![
                ("ok", Value::Bool(false)),
                (
                    "error",
                    s(&format!("unknown room {}", repr_str(&str_of(name)))),
                ),
                ("rooms", sorted_keys(&targets)),
            ])))
        }
    };
    let key_s = as_str(&key).unwrap_or_default();
    if let Some(refused) = room_refusal(&key, &target)? {
        return Err(exit_json(obj(vec![
            ("ok", Value::Bool(false)),
            ("room", key.clone()),
            ("refused", s(refused)),
            ("error", s(&refusal_text(refused, &key_s))),
        ])));
    }
    Ok((key_s, target))
}

// ---------------------------------------------------------------- audio

const TTS_RATE: i64 = net::TTS_RATE;

pub fn upsample_2x(pcm: &[u8]) -> Vec<u8> {
    let count = pcm.len() / 2;
    let samples: Vec<i32> = (0..count)
        .map(|i| i32::from(i16::from_le_bytes([pcm[2 * i], pcm[2 * i + 1]])))
        .collect();
    let mut out = Vec::with_capacity(count * 4);
    for i in 0..count {
        let a = samples[i];
        let b = if i + 1 < count { samples[i + 1] } else { a };
        out.extend_from_slice(&(a as i16).to_le_bytes());
        out.extend_from_slice(&((a + b).div_euclid(2) as i16).to_le_bytes());
    }
    out
}

use render::wav_header;

fn to_wav(pcm: &[u8], rate: i64) -> Vec<u8> {
    let mut out = wav_header(pcm.len() as i64, rate);
    out.extend_from_slice(pcm);
    out
}

/// `wav_info(wav)`: (rate, channels, duration_ms).
fn wav_info(wav: &[u8]) -> R<(i64, i64, f64)> {
    if wav.get(..4) != Some(b"RIFF") || wav.get(8..12) != Some(b"WAVE") {
        return err("ValueError", "not a RIFF/WAVE file");
    }
    let (Some(ch), Some(rt)) = (wav.get(22..24), wav.get(24..28)) else {
        return Err(Fail::Py(PyErr::in_module(
            "struct",
            "error",
            "unpack requires a buffer of 2 bytes",
        )));
    };
    let channels = i64::from(u16::from_le_bytes([ch[0], ch[1]]));
    let rate = i64::from(u32::from_le_bytes([rt[0], rt[1], rt[2], rt[3]]));
    let data_len = wav.len().saturating_sub(44) as i64;
    if rate == 0 {
        return err("ZeroDivisionError", "float division by zero");
    }
    let ms = data_len as f64 / 2.0 / channels.max(1) as f64 / rate as f64 * 1000.0;
    Ok((rate, channels, ms))
}

// ---------------------------------------------------------------- drivers

struct PlayContext {
    room: String,
    url: String,
    wav: Vec<u8>,
    audible_ms: f64,
    text: Option<String>,
    settle_s: f64,
    volume: i64,
    clip: clip_volume::ClipVolume,
    t_call: f64,
    streamed: bool, // The url grows while the line renders (ctx.wav stays empty)
    /// A streamed upnp play's job: its real end (the PCM sent, known when the stream closes) sets the ack
    /// loop's and the volume restore's deadline in place of the provisional length.
    job: Option<std::sync::Arc<Mutex<net::Job>>>,
}

impl PlayContext {
    fn new(
        room: &str,
        target: &Value,
        wav: Vec<u8>,
        audible_ms: f64,
        text: Option<String>,
        settle_s: f64,
    ) -> R<Self> {
        let clip = clip_volume::ClipVolume::from_target(target)?;
        let volume = clip.pick(None).0;
        Ok(PlayContext {
            room: room.to_string(),
            url: String::new(),
            wav,
            audible_ms,
            text,
            settle_s,
            volume,
            clip,
            t_call: 0.0,
            streamed: false,
            job: None,
        })
    }

    fn deadline(&self) -> f64 {
        let provisional = self.t_call + self.audible_ms + self.settle_s * 1000.0;
        let Some(job) = &self.job else {
            return provisional;
        };
        let j = job.lock().expect("job lock");
        let set = |t: Option<f64>| t.filter(|v| *v != 0.0);
        if set(j.t_render_done).is_some() || j.error.is_some() {
            // the stream closed: what it sent plays from its first byte, and not before the play call
            let start = set(j.t_first_sent).unwrap_or(self.t_call).max(self.t_call);
            let audible = j.pcm_bytes as f64 / 2.0 / j.out_rate.max(1) as f64 * 1000.0;
            return start + audible + self.settle_s * 1000.0;
        }
        if set(j.t_get).is_some() {
            // fetched and still rendering: the end is not known yet, so the wait rolls on
            return now_ms() + 1000.0;
        }
        provisional
    }
}

fn ms_since(t: f64) -> Value {
    Value::int(py_round(now_ms() - t))
}

fn ack(source: &str, detail: &str, ms: i64) -> Value {
    obj(vec![
        ("source", s(source)),
        ("detail", s(detail)),
        ("ms", Value::int(ms)),
    ])
}

struct Ha {
    target: Value,
    base: String,
    token: Option<String>,
    entity: Value,
    mode: Value,
}

impl Ha {
    fn new(target: &Value) -> R<Self> {
        let fallback = get_or(target, "ha_url", s("http://127.0.0.1:8123"))?;
        let raw = match env("HA_URL") {
            Some(v) => s(&v),
            None => fallback,
        };
        let Some(base) = as_str(&raw) else {
            return Err(no_attr(&raw, "rstrip"));
        };
        Ok(Ha {
            target: target.clone(),
            base: base.trim_end_matches('/').to_string(),
            token: env("HA_LONG_LIVED_TOKEN"),
            entity: index(target, "entity")?,
            mode: get_or(target, "mode", s("announce"))?,
        })
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: f64,
    ) -> R<(u16, Option<Value>)> {
        let Some(token) = &self.token else {
            return err(
                "RuntimeError",
                format!("HA_LONG_LIVED_TOKEN missing (env or {})", paths().env_file),
            );
        };
        let data = body.map(|b| pyjson::dumps(b, None).into_bytes());
        let (status, raw) = net::urlopen(
            &format!("{}{path}", self.base),
            method,
            &[
                ("Authorization", format!("Bearer {token}")),
                ("Content-Type", "application/json".to_string()),
            ],
            data.as_deref(),
            timeout,
        )
        .map_err(|e| byte_range::redact_py_err(e, token))?;
        if raw.is_empty() {
            return Ok((status, None));
        }
        let value = pyjson::loads_bytes(&raw).map_err(|(name, msg)| {
            let module = if name == "JSONDecodeError" {
                "json.decoder"
            } else {
                ""
            };
            Fail::Py(PyErr::in_module(module, name, msg))
        })?;
        Ok((status, Some(value)))
    }

    fn state(&self) -> R<Value> {
        let ent = byte_range::checked_ha_entity(&py_str(&self.entity))?;
        let (_, st) = self.request("GET", &format!("/api/states/{ent}"), None, 15.0)?;
        let st = st.unwrap_or(Value::Null);
        let a = get_or(&st, "attributes", Value::Dict(Vec::new()))?;
        Ok(obj(vec![
            ("state", get(&st, "state")?.unwrap_or(Value::Null)),
            (
                "volume_level",
                get(&a, "volume_level")?.unwrap_or(Value::Null),
            ),
            (
                "media_content_id",
                get(&a, "media_content_id")?.unwrap_or(Value::Null),
            ),
            (
                "media_title",
                get(&a, "media_title")?.unwrap_or(Value::Null),
            ),
        ]))
    }

    fn probe(&self, name: &str) -> R<Value> {
        let st = self.state()?;
        let mut out = obj(vec![
            ("driver", s(name)),
            ("entity", self.entity.clone()),
            ("mode", self.mode.clone()),
            ("reachable", Value::Bool(true)),
        ]);
        update(&mut out, &st);
        Ok(out)
    }

    fn transport(&self, verb: &str) -> R<Value> {
        let pre = get(&self.state()?, "state")?.unwrap_or(Value::Null);
        let (want_state, service) = if verb == "pause" {
            ("playing", "media_pause")
        } else {
            ("paused", "media_play")
        };
        if !py_eq(&pre, &s(want_state)) {
            return Ok(obj(vec![
                ("pre_state", pre.clone()),
                (
                    "skipped",
                    s(&format!("player is {}, not {want_state}", py_str(&pre))),
                ),
            ]));
        }
        let (status, _) = self.request(
            "POST",
            &format!("/api/services/media_player/{service}"),
            Some(&obj(vec![("entity_id", self.entity.clone())])),
            15.0,
        )?;
        Ok(obj(vec![
            ("pre_state", pre),
            ("service", s(service)),
            ("status", Value::int(i64::from(status))),
        ]))
    }

    fn play(&self, ctx: &mut PlayContext) -> R<Value> {
        let pre = self.state()?;
        let mut out = obj(vec![("pre", pre.clone()), ("mode", self.mode.clone())]);
        let mut body = obj(vec![
            ("entity_id", self.entity.clone()),
            ("media_content_id", s(&ctx.url)),
            ("media_content_type", s("music")),
        ]);
        let announce = py_eq(&self.mode, &s("announce"));
        if announce {
            set(&mut body, "announce", Value::Bool(true));
            set(
                &mut body,
                "extra",
                obj(vec![("volume", Value::int(ctx.volume))]),
            );
        } else {
            let level = Value::Float(ctx.volume as f64 / 100.0);
            self.request(
                "POST",
                "/api/services/media_player/volume_set",
                Some(&obj(vec![
                    ("entity_id", self.entity.clone()),
                    ("volume_level", level.clone()),
                ])),
                15.0,
            )?;
            set(&mut out, "volume_set", level);
        }
        ctx.t_call = now_ms();
        let status = match self.request(
            "POST",
            "/api/services/media_player/play_media",
            Some(&body),
            15.0,
        ) {
            Ok((status, _)) => status,
            Err(Fail::Py(e)) if e.name == "HTTPError" => {
                let (code, raw) = e.http.clone().unwrap_or((0, Vec::new()));
                let detail: String = String::from_utf8_lossy(&raw).chars().take(300).collect();
                if code == 400 && detail.contains("media_content") {
                    let mut body2 = Value::Dict(match &body {
                        Value::Dict(items) => items
                            .iter()
                            .filter(|(k, _)| !lossy(k).starts_with("media_content"))
                            .cloned()
                            .collect(),
                        _ => Vec::new(),
                    });
                    set(
                        &mut body2,
                        "media",
                        obj(vec![
                            ("media_content_id", s(&ctx.url)),
                            ("media_content_type", s("music")),
                        ]),
                    );
                    self.request(
                        "POST",
                        "/api/services/media_player/play_media",
                        Some(&body2),
                        15.0,
                    )?
                    .0
                } else {
                    return Err(Fail::Py(e));
                }
            }
            Err(other) => return Err(other),
        };
        set(&mut out, "play_media_status", Value::int(i64::from(status)));
        set(&mut out, "play_media_call_ms", ms_since(ctx.t_call));
        let mut transitions = Vec::new();
        let mut last = pre.clone();
        let mut departed = false;
        let mut acked: Option<f64> = None;
        let field = |v: &Value, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
        while now_ms() < ctx.deadline() {
            let cur = self.state()?;
            if !py_eq(&cur, &last) {
                let mut row = obj(vec![("at_ms", ms_since(ctx.t_call))]);
                update(&mut row, &cur);
                transitions.push(row);
                if !py_eq(&field(&cur, "state"), &field(&pre, "state"))
                    || !py_eq(
                        &field(&cur, "media_content_id"),
                        &field(&pre, "media_content_id"),
                    )
                {
                    departed = true;
                } else if departed && py_eq(&field(&cur, "state"), &field(&pre, "state")) {
                    acked = Some(now_ms() - ctx.t_call);
                    break;
                }
                last = cur;
            }
            sleep(0.1);
        }
        set(&mut out, "ha_transitions", Value::List(transitions));
        let pre_volume = field(&pre, "volume_level");
        if !announce && !matches!(pre_volume, Value::Null) {
            self.request(
                "POST",
                "/api/services/media_player/volume_set",
                Some(&obj(vec![
                    ("entity_id", self.entity.clone()),
                    ("volume_level", pre_volume.clone()),
                ])),
                15.0,
            )?;
            set(&mut out, "volume_restored", pre_volume);
        }
        set(
            &mut out,
            "ack",
            match acked {
                Some(ms) => ack("measured", "state_transition", py_round(ms)),
                None => Value::Null,
            },
        );
        Ok(out)
    }
}

struct Alexa {
    ha: Ha,
    mode: Value,
    notify_service: String,
    lead_ms: f64,
    ms_per_char: f64,
}

impl Alexa {
    fn new(target: &Value) -> R<Self> {
        let ha = Ha::new(target)?;
        if let Some(refused) = room_refusal(&s(""), target)? {
            return err("ValueError", format!("alexa target refused ({refused})"));
        }
        let mode = get_or(target, "mode", s("tts"))?;
        if !(py_eq(&mode, &s("tts")) || py_eq(&mode, &s("announce"))) {
            return err(
                "ValueError",
                format!("alexa mode must be tts or announce, not {}", repr(&mode)),
            );
        }
        let notify = match get(target, "notify")? {
            Some(n) if n.truthy() => n,
            _ => {
                let Some(entity) = as_str(&ha.entity) else {
                    return Err(no_attr(&ha.entity, "split"));
                };
                let tail = entity.split_once('.').map_or(entity.as_str(), |(_, t)| t);
                s(&format!("notify.alexa_media_{tail}"))
            }
        };
        let Some(notify) = as_str(&notify) else {
            return Err(no_attr(&notify, "startswith"));
        };
        let notify_service = match notify.strip_prefix("notify.") {
            Some(_) => notify
                .split_once('.')
                .map_or(notify.clone(), |(_, t)| t.to_string()),
            None => notify.clone(),
        };
        let lead_ms = py_float_of(&get_or(target, "lead_ms", Value::int(1500))?)?;
        let ms_per_char = py_float_of(&get_or(target, "ms_per_char", Value::int(70))?)?;
        Ok(Alexa {
            ha,
            mode,
            notify_service,
            lead_ms,
            ms_per_char,
        })
    }

    fn probe(&self) -> R<Value> {
        let st = self.ha.state()?;
        let mut out = obj(vec![
            ("driver", s("alexa")),
            ("entity", self.ha.entity.clone()),
            ("notify", s(&format!("notify.{}", self.notify_service))),
            ("mode", self.mode.clone()),
            ("voice", s("alexa")),
            ("reachable", Value::Bool(true)),
        ]);
        update(&mut out, &st);
        Ok(out)
    }

    fn say(&self, text: &str) -> R<Value> {
        let mut data = obj(vec![("type", self.mode.clone())]);
        if let Some(method) = get(&self.ha.target, "method")?.filter(|m| m.truthy()) {
            set(&mut data, "method", method);
        }
        let body = obj(vec![("message", s(text)), ("data", data)]);
        let t_call = now_ms();
        let (status, _) = self.ha.request(
            "POST",
            &format!("/api/services/notify/{}", self.notify_service),
            Some(&body),
            15.0,
        )?;
        let mut out = obj(vec![
            ("voice", s("alexa")),
            ("mode", self.mode.clone()),
            ("notify", s(&format!("notify.{}", self.notify_service))),
            ("notify_status", Value::int(i64::from(status))),
            ("notify_call_ms", ms_since(t_call)),
        ]);
        let chars = text.chars().count() as f64;
        let estimate = self.lead_ms + self.ms_per_char * chars;
        let remaining = estimate - (now_ms() - t_call);
        if remaining > 0.0 {
            sleep(remaining / 1000.0);
        }
        set(
            &mut out,
            "audible_ms_estimate",
            Value::int(py_round(self.ms_per_char * chars)),
        );
        set(
            &mut out,
            "ack",
            ack(
                "estimated",
                "notify_accepted_plus_audible_estimate",
                py_round(estimate).max(1),
            ),
        );
        Ok(out)
    }
}

const UPNP_AVT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const UPNP_RC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
/// How long past the audible estimate a upnp play waits for the
/// renderer's first GET before it ends `renderer_did_not_fetch`.
const NO_FETCH_GRACE_MS: f64 = 5000.0;
/// The typed reason of a play the renderer never fetched.
pub const RENDERER_DID_NOT_FETCH: &str = "renderer_did_not_fetch";

/// Whether the renderer fetched the clip: a GET answered 2xx, from the
/// target's own address when the target names an IP literal (a probe from
/// another host, such as a laptop's curl, is not the renderer).
fn renderer_fetched(rows: &[net::Row], host: &str) -> bool {
    let literal = host.parse::<std::net::IpAddr>().is_ok();
    rows.iter().any(|r| {
        r.method == "GET" && (200..300).contains(&r.status) && (!literal || r.peer == host)
    })
}

fn soap(
    url: &str,
    service: &str,
    action: &str,
    args: &[(&str, String)],
    timeout: f64,
) -> R<String> {
    let body_args: String = args
        .iter()
        .map(|(k, v)| format!("<{k}>{v}</{k}>"))
        .collect();
    let envelope = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} xmlns:u=\"{service}\">{body_args}</u:{action}></s:Body></s:Envelope>"
    );
    let (_, body) = net::urlopen(
        url,
        "POST",
        &[
            ("Content-Type", "text/xml; charset=\"utf-8\"".to_string()),
            ("SOAPACTION", format!("\"{service}#{action}\"")),
        ],
        Some(envelope.as_bytes()),
        timeout,
    )?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_text(doc: &str, tag: &str) -> Option<String> {
    let start = match doc.find(&format!("<{tag}>")) {
        Some(at) => at + tag.len() + 2,
        None => {
            let at = doc.find(&format!("<{tag} "))?;
            doc[at..].find('>').map(|k| at + k)? + 1
        }
    };
    let end = doc[start..].find(&format!("</{tag}>"))? + start;
    Some(doc[start..end].to_string())
}

struct Upnp {
    target: Value,
    host: Value,
    base: String,
    desc_path: Value,
    controls: Option<Vec<(String, Value)>>,
}

impl Upnp {
    fn new(target: &Value) -> R<Self> {
        let host = index(target, "host")?;
        let port = py_int_of(&get_or(target, "port", Value::int(1400))?)?;
        let desc_path = get_or(target, "desc_path", s("/xml/device_description.xml"))?;
        Ok(Upnp {
            target: target.clone(),
            base: format!("http://{}:{port}", py_str(&host)),
            host,
            desc_path,
            controls: None,
        })
    }

    fn controls(&mut self) -> R<Vec<(String, Value)>> {
        if let Some(c) = &self.controls {
            return Ok(c.clone());
        }
        let mut explicit: Vec<(String, Value)> = Vec::new();
        for (service, key) in [
            (UPNP_AVT, "avtransport_control"),
            (UPNP_RC, "rendering_control"),
        ] {
            if let Some(v) = self.target.get(key) {
                explicit.push((service.to_string(), v.clone()));
            }
        }
        if explicit.len() == 2 {
            self.controls = Some(explicit.clone());
            return Ok(explicit);
        }
        let (_, raw) = net::urlopen(
            &format!("{}{}", self.base, py_str(&self.desc_path)),
            "GET",
            &[],
            None,
            5.0,
        )?;
        let desc = String::from_utf8_lossy(&raw).into_owned();
        let mut found: Vec<(String, Value)> = Vec::new();
        let mut pos = 0usize;
        loop {
            let Some(start) = desc[pos.min(desc.len())..]
                .find("<service>")
                .map(|k| k + pos)
            else {
                break;
            };
            let end = desc[start..]
                .find("</service>")
                .map(|k| (k + start) as i64)
                .unwrap_or(-1);
            let block = if end >= 0 {
                &desc[start..usize::try_from(end).unwrap_or(0)]
            } else {
                &desc[start..desc.len().saturating_sub(1).max(start)]
            };
            let service_type = xml_text(block, "serviceType").unwrap_or_default();
            let control = xml_text(block, "controlURL").unwrap_or_default();
            if (service_type == UPNP_AVT || service_type == UPNP_RC)
                && !found.iter().any(|(k, _)| *k == service_type)
            {
                let control = if control.starts_with('/') {
                    control
                } else {
                    format!("/{control}")
                };
                found.push((service_type, s(&control)));
            }
            pos = usize::try_from(end + 1).unwrap_or(0);
        }
        for (k, v) in explicit {
            match found.iter_mut().find(|(x, _)| *x == k) {
                Some(slot) => slot.1 = v,
                None => found.push((k, v)),
            }
        }
        let missing: Vec<&str> = [UPNP_AVT, UPNP_RC]
            .into_iter()
            .filter(|svc| !found.iter().any(|(k, _)| k == svc))
            .collect();
        if !missing.is_empty() {
            let list: Vec<String> = missing.iter().map(|m| format!("'{m}'")).collect();
            return err(
                "RuntimeError",
                format!("renderer at {} lacks [{}]", self.base, list.join(", ")),
            );
        }
        self.controls = Some(found.clone());
        Ok(found)
    }

    fn control(&mut self, service: &str) -> R<String> {
        let controls = self.controls()?;
        let v = controls
            .iter()
            .find(|(k, _)| k == service)
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        match v {
            Value::Str(t) => Ok(format!("{}{}", self.base, lossy(&t))),
            other => err(
                "TypeError",
                format!(
                    "can only concatenate str (not \"{}\") to str",
                    type_name(&other)
                ),
            ),
        }
    }

    fn avt(&mut self, action: &str, args: &[(&str, String)]) -> R<String> {
        let url = self.control(UPNP_AVT)?;
        let mut all = vec![("InstanceID", "0".to_string())];
        all.extend(args.iter().cloned());
        soap(&url, UPNP_AVT, action, &all, 6.0)
    }

    fn rc(&mut self, action: &str, args: &[(&str, String)]) -> R<String> {
        let url = self.control(UPNP_RC)?;
        let mut all = vec![
            ("InstanceID", "0".to_string()),
            ("Channel", "Master".to_string()),
        ];
        all.extend(args.iter().cloned());
        soap(&url, UPNP_RC, action, &all, 6.0)
    }

    fn transport_state(&mut self) -> R<Option<String>> {
        Ok(xml_text(
            &self.avt("GetTransportInfo", &[])?,
            "CurrentTransportState",
        ))
    }

    fn volume(&mut self) -> R<Option<i64>> {
        let value = xml_text(&self.rc("GetVolume", &[])?, "CurrentVolume");
        match value {
            Some(v) if !v.is_empty() && v.chars().all(|c| pyjson::is_digit(u32::from(c))) => {
                Ok(Some(py_int_of(&s(&v))?))
            }
            _ => Ok(None),
        }
    }

    fn probe(&mut self) -> R<Value> {
        let controls = self.controls()?;
        let state = self.transport_state()?;
        let volume = self.volume()?;
        Ok(obj(vec![
            ("driver", s("upnp")),
            ("host", self.host.clone()),
            ("reachable", Value::Bool(true)),
            (
                "controls",
                Value::Dict(controls.into_iter().map(|(k, v)| (str_of(&k), v)).collect()),
            ),
            ("transport_state", opt_str(state)),
            ("volume", volume.map_or(Value::Null, Value::int)),
        ]))
    }

    /// A renderer left PLAYING (some sit so for days
    /// after a clip) gets a Stop before the new URI. A Stop the
    /// renderer refuses is recorded and the play goes on.
    fn stop_first(&mut self, out: &mut Value) -> R<Option<String>> {
        let stopped = match self.avt("Stop", &[]) {
            Ok(_) => true,
            Err(Fail::Py(e)) => {
                set(out, "stop_error", named(&e));
                false
            }
            Err(other) => return Err(other),
        };
        let after = self.transport_state()?;
        set(out, "pre_state", s("PLAYING"));
        set(out, "stopped_first", Value::Bool(stopped));
        set(out, "post_stop_state", opt_str(after.clone()));
        Ok(after)
    }

    /// `pause` / `resume`: pause a PLAYING renderer, as a Stop
    /// when it has no Pause (the AVTransport action is optional; a renderer
    /// without it answers the call with a SOAP fault); resume only a
    /// PAUSED_PLAYBACK one, so a Stop-shaped pause is never replayed.
    fn transport(&mut self, verb: &str) -> R<Value> {
        let pre = self.transport_state()?;
        let want = if verb == "pause" {
            "PLAYING"
        } else {
            "PAUSED_PLAYBACK"
        };
        if pre.as_deref() != Some(want) {
            let shown = pre.clone().unwrap_or_else(|| "None".to_string());
            return Ok(obj(vec![
                ("pre_state", opt_str(pre)),
                ("skipped", s(&format!("player is {shown}, not {want}"))),
            ]));
        }
        if verb != "pause" {
            self.avt("Play", &[("Speed", "1".to_string())])?;
            return Ok(obj(vec![
                ("pre_state", opt_str(pre)),
                ("action", s("Play")),
            ]));
        }
        match self.avt("Pause", &[]) {
            Ok(_) => Ok(obj(vec![
                ("pre_state", opt_str(pre)),
                ("action", s("Pause")),
                ("paused_as", s("pause")),
            ])),
            Err(Fail::Py(e)) => {
                self.avt("Stop", &[])?;
                Ok(obj(vec![
                    ("pre_state", opt_str(pre)),
                    ("action", s("Stop")),
                    ("paused_as", s("stop")),
                    ("pause_error", named(&e)),
                ]))
            }
            Err(other) => Err(other),
        }
    }

    fn play(&mut self, ctx: &mut PlayContext, server: &net::UrlServer) -> R<Value> {
        let pre_state = self.transport_state()?;
        let pre_volume = self.volume()?;
        let mut out = obj(vec![(
            "pre",
            obj(vec![
                ("transport_state", opt_str(pre_state.clone())),
                ("volume", pre_volume.map_or(Value::Null, Value::int)),
            ]),
        )]);
        let mut last = pre_state.clone();
        if pre_state.as_deref() == Some("PLAYING") {
            last = self.stop_first(&mut out)?;
        }
        if pre_volume.is_some() {
            self.rc("SetVolume", &[("DesiredVolume", ctx.volume.to_string())])?;
            set(&mut out, "volume_set", Value::int(ctx.volume));
        }
        let text = match &ctx.text {
            Some(t) if !t.is_empty() => t.clone(),
            _ => "vulpine".to_string(),
        };
        let title = xml_escape(&text.chars().take(60).collect::<String>());
        let meta = xml_escape(&format!(
            "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"vulpine\" parentID=\"0\" restricted=\"1\"><dc:title>{title}</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo=\"http-get:*:audio/wav:*\">{}</res></item></DIDL-Lite>",
            xml_escape(&ctx.url)
        ));
        ctx.t_call = now_ms();
        self.avt(
            "SetAVTransportURI",
            &[
                ("CurrentURI", xml_escape(&ctx.url)),
                ("CurrentURIMetaData", meta),
            ],
        )?;
        self.avt("Play", &[("Speed", "1".to_string())])?;
        set(&mut out, "play_call_ms", ms_since(ctx.t_call));
        let mut transitions = Vec::new();
        let mut seen_playing = false;
        let mut acked: Option<f64> = None;
        // Until the renderer fetches the clip, wait at least the
        // audible estimate + NO_FETCH_GRACE_MS (a short --settle-s would end
        // the wait before a slow renderer's first GET).
        let host = py_str(&self.host);
        let no_fetch_deadline = ctx.t_call + ctx.audible_ms + NO_FETCH_GRACE_MS;
        loop {
            let deadline = if renderer_fetched(&server.fetch_summary(ctx.t_call).2, &host) {
                ctx.deadline()
            } else {
                ctx.deadline().max(no_fetch_deadline)
            };
            if now_ms() >= deadline {
                break;
            }
            let cur = self.transport_state()?;
            if cur != last {
                transitions.push(obj(vec![
                    ("at_ms", ms_since(ctx.t_call)),
                    ("transport_state", opt_str(cur.clone())),
                ]));
                if cur.as_deref() == Some("PLAYING") {
                    seen_playing = true;
                } else if seen_playing
                    && matches!(
                        cur.as_deref(),
                        Some("STOPPED" | "NO_MEDIA_PRESENT" | "PAUSED_PLAYBACK")
                    )
                {
                    acked = Some(now_ms() - ctx.t_call);
                    break;
                }
                last = cur;
            }
            sleep(0.2);
        }
        set(&mut out, "transport_transitions", Value::List(transitions));
        if let Some(v) = pre_volume {
            self.rc("SetVolume", &[("DesiredVolume", v.to_string())])?;
            set(&mut out, "volume_restored", Value::int(v));
        }
        set(
            &mut out,
            "ack",
            match acked {
                Some(ms) => ack("measured", "state_transition", py_round(ms)),
                None => Value::Null,
            },
        );
        Ok(out)
    }
}

fn opt_str(v: Option<String>) -> Value {
    v.map_or(Value::Null, |t| s(&t))
}

const SONOS_API_KEY: &str = "123e4567-e89b-12d3-a456-426655440000";

struct Sonos {
    host: Value,
    port: i64,
    player_id: Value,
    inbox: sonos_cmd::SonosInbox,
    /// The player's group (from `getGroups`) and whether it is a home-theatre player.
    group: Option<sonos_state::Group>,
    home_theater: bool,
    /// The address the speaker was found at when its saved one answered nothing.
    moved_from: Option<Value>,
    /// The target as saved (its names tell the speaker apart when its address moved).
    target_hint: Value,
    /// The dial `open` failed on: a probe says what the socket said, a speak says the speaker is not answering.
    dial_failed: Option<PyErr>,
}

/// `a, b = msg` for a decoded message.
fn unpack2(msg: &Value) -> R<(Value, Value)> {
    let items: Vec<Value> = match msg {
        Value::List(items) => items.clone(),
        Value::Dict(items) => items.iter().map(|(k, _)| Value::Str(k.clone())).collect(),
        Value::Str(t) => t.iter().map(|c| Value::Str(vec![*c])).collect(),
        other => {
            return err(
                "TypeError",
                format!("cannot unpack non-iterable {} object", type_name(other)),
            )
        }
    };
    match items.len() {
        2 => Ok((items[0].clone(), items[1].clone())),
        n if n < 2 => err(
            "ValueError",
            format!("not enough values to unpack (expected 2, got {n})"),
        ),
        _ => err("ValueError", "too many values to unpack (expected 2)"),
    }
}

fn json_loads_text(text: &str) -> R<Value> {
    pyjson::loads(&str_of(text))
        .map_err(|m| Fail::Py(PyErr::in_module("json.decoder", "JSONDecodeError", m)))
}

impl Sonos {
    fn new(target: &Value) -> R<Self> {
        let host = index(target, "host")?;
        let port = py_int_of(&get_or(target, "port", Value::int(1443))?)?;
        Ok(Sonos {
            host,
            port,
            player_id: get(target, "player_id")?.unwrap_or(Value::Null),
            inbox: sonos_cmd::SonosInbox::new(),
            group: None,
            home_theater: false,
            moved_from: None,
            target_hint: target.clone(),
            dial_failed: None,
        })
    }

    fn open(&mut self) -> R<net::TlsWebSocket> {
        const PATH: &str = "/websocket/api";
        let headers = [
            ("X-Sonos-Api-Key", SONOS_API_KEY),
            ("Sec-WebSocket-Protocol", "v1.api.smartspeaker.audio"),
        ];
        let host = py_str(&self.host);
        let Ok(port) = u16::try_from(self.port) else {
            return Err(Fail::Py(PyErr::new(
                "OverflowError",
                "getsockaddrarg: port must be 0-65535.",
            )));
        };
        net::TlsWebSocket::check_handshake(&host, PATH, &headers)?;
        let dialled = sonos_find::connect(&self.target_hint, &host, port).inspect_err(|e| {
            self.dial_failed = Some(e.clone());
        })?;
        let ws =
            net::TlsWebSocket::open_over(dialled.raw, &dialled.host, dialled.port, PATH, &headers)?;
        if dialled.host != host {
            self.moved_from = Some(std::mem::replace(&mut self.host, s(&dialled.host)));
            self.port = i64::from(dialled.port);
        }
        Ok(ws)
    }

    fn command(
        &mut self,
        ws: &mut net::TlsWebSocket,
        command: Value,
        options: Option<Value>,
        timeout: f64,
    ) -> R<Value> {
        self.inbox.command(ws, command, options, timeout)
    }

    fn resolve_player(&mut self, ws: &mut net::TlsWebSocket) -> R<Value> {
        if self.player_id.truthy() {
            return Ok(self.player_id.clone());
        }
        let (header, _) = unpack2(&self.command(ws, Value::Dict(Vec::new()), None, 6.0)?)?;
        let household = get(&header, "householdId")?.unwrap_or(Value::Null);
        if !household.truthy() {
            return err("RuntimeError", "sonos: no householdId in response");
        }
        let (header, data) = unpack2(&self.command(
            ws,
            obj(vec![
                ("namespace", s("groups:1")),
                ("command", s("getGroups")),
                ("householdId", household),
            ]),
            None,
            6.0,
        )?)?;
        if !get(&header, "success")?.is_some_and(|v| v.truthy()) {
            return err(
                "RuntimeError",
                format!("sonos getGroups failed: {}", py_str(&data)),
            );
        }
        let me = s(&format!(
            "wss://{}:{}/websocket/api",
            py_str(&self.host),
            self.port
        ));
        let players = get_or(&data, "players", Value::List(Vec::new()))?;
        for player in py_iter(&players)? {
            if py_eq(&get(&player, "websocketUrl")?.unwrap_or(Value::Null), &me) {
                let caps = get_or(&player, "capabilities", Value::List(Vec::new()))?;
                if !py_contains(&caps, &s("AUDIO_CLIP"))? {
                    return err("RuntimeError", "sonos player lacks AUDIO_CLIP");
                }
                self.player_id = index(&player, "id")?;
                self.home_theater = py_contains(&caps, &s("HT_PLAYBACK"))?;
                self.group = sonos_state::group_of(&data, &self.player_id);
                return Ok(self.player_id.clone());
            }
        }
        err(
            "RuntimeError",
            "sonos: this player not found in its own group data",
        )
    }

    fn probe(&mut self) -> R<Value> {
        let mut ws = self.open()?;
        let result = self.resolve_player(&mut ws);
        ws.close();
        let player = result?;
        Ok(obj(vec![
            ("driver", s("sonos_clip")),
            ("host", self.host.clone()),
            ("reachable", Value::Bool(true)),
            ("player_id", player),
        ]))
    }

    fn play(&mut self, ctx: &mut PlayContext) -> R<Value> {
        let mut ws = match self.open() {
            Ok(ws) => ws,
            Err(other) => {
                return Err(self
                    .dial_failed
                    .as_ref()
                    .map_or(other, sonos_find::unreachable));
            }
        };
        let result = self.play_on(&mut ws, ctx);
        ws.close();
        let mut result = result?;
        if let Some(old) = &self.moved_from {
            set(&mut result, "host_moved_from", old.clone());
            set(&mut result, "host_found", self.host.clone());
        }
        Ok(result)
    }

    fn play_on(&mut self, ws: &mut net::TlsWebSocket, ctx: &mut PlayContext) -> R<Value> {
        let mut out = obj(vec![]);
        let player = self.resolve_player(ws)?;
        set(&mut out, "player_id", player.clone());
        let (head, _) = unpack2(&self.command(
            ws,
            obj(vec![
                ("namespace", s("audioClip:1")),
                ("command", s("subscribe")),
                ("playerId", player.clone()),
            ]),
            None,
            6.0,
        )?)?;
        set(
            &mut out,
            "status_subscribed",
            Value::Bool(get(&head, "success")?.is_some_and(|v| v.truthy())),
        );
        // The state read goes out beside the volume read (one round trip, not two)
        let group = self
            .group
            .clone()
            .filter(|_| self.home_theater || ctx.clip.wants_state());
        let ask = clip_volume::ask(&player);
        let meta = group.as_ref().map(sonos_state::metadata_ask);
        let vol_cmd = self.inbox.send(ws, &ask, None).ok();
        let meta_cmd = meta
            .as_ref()
            .and_then(|m| self.inbox.send(ws, m, None).ok().map(|id| (m, id)));
        let asked = vol_cmd.and_then(|id| self.inbox.reply(ws, &ask, id.as_deref(), 2.0).ok());
        let meta_answer =
            meta_cmd.and_then(|(m, id)| self.inbox.reply(ws, m, id.as_deref(), 2.0).ok());
        let state = sonos_state::read(group.as_ref(), |_| meta_answer);
        let volume = clip_volume::follow_in(&ctx.clip, asked.as_ref(), state, &mut out);
        ctx.t_call = now_ms();
        let (header, data) = unpack2(&self.command(
            ws,
            obj(vec![
                ("namespace", s("audioClip:1")),
                ("command", s("loadAudioClip")),
                ("playerId", player),
            ]),
            Some(obj(vec![
                ("name", s("vulpine")),
                ("appId", s("com.voidfab.vulpine")),
                ("streamUrl", s(&ctx.url)),
                ("volume", Value::int(volume)),
            ])),
            6.0,
        )?)?;
        set(&mut out, "load_call_ms", ms_since(ctx.t_call));
        let success = get(&header, "success")?.is_some_and(|v| v.truthy());
        set(&mut out, "load_success", Value::Bool(success));
        if !success {
            return err(
                "RuntimeError",
                format!("loadAudioClip failed: {}", py_str(&data)),
            );
        }
        let clip_id = get(&data, "id")?.unwrap_or(Value::Null);
        set(&mut out, "clip_id", clip_id.clone());
        let mut statuses = Vec::new();
        let mut acked: Option<f64> = None;
        while now_ms() < ctx.deadline() {
            let msg = if let Some(ev) = self.inbox.take_event() {
                ev
            } else {
                let remaining = (ctx.deadline() - now_ms()) / 1000.0;
                // max(0.2, min(remaining, 5.0)), Python's order of the two
                #[allow(
                    clippy::manual_clamp,
                    reason = "max(0.2, min(remaining, 5.0)) in Python's order: a NaN answers 5.0, clamp would answer NaN"
                )]
                let wait = remaining.min(5.0).max(0.2);
                let text = match ws.recv_text(wait) {
                    Ok(t) => t,
                    Err(e) if e.name == "timeout" => {
                        timed_out(wait);
                        continue;
                    }
                    Err(other) => return Err(Fail::Py(other)),
                };
                let Some(text) = text else {
                    break;
                };
                match pyjson::loads(&str_of(&text)) {
                    Ok(m) => m,
                    Err(_) => continue,
                }
            };
            let (head, body) = match &msg {
                Value::List(items) => {
                    let mut all = items.clone();
                    all.push(Value::Dict(Vec::new()));
                    all.truncate(2);
                    unpack2(&Value::List(all))?
                }
                _ => (Value::Dict(Vec::new()), Value::Dict(Vec::new())),
            };
            if py_eq(
                &get(&head, "type")?.unwrap_or(Value::Null),
                &s("audioClipStatus"),
            ) {
                let clips = get_or(&body, "audioClips", Value::List(Vec::new()))?;
                for clip in py_iter(&clips)? {
                    if py_eq(&get(&clip, "id")?.unwrap_or(Value::Null), &clip_id) {
                        let status = get(&clip, "status")?.unwrap_or(Value::Null);
                        statuses.push(obj(vec![
                            ("at_ms", ms_since(ctx.t_call)),
                            ("status", status.clone()),
                        ]));
                        if ["DONE", "DISMISSED", "INTERRUPTED", "ERROR"]
                            .iter()
                            .any(|d| py_eq(&status, &s(d)))
                        {
                            acked = Some(now_ms() - ctx.t_call);
                        }
                    }
                }
                if acked.is_some() {
                    break;
                }
            }
        }
        set(&mut out, "clip_statuses", Value::List(statuses));
        set(
            &mut out,
            "ack",
            match acked {
                Some(ms) => ack("measured", "clip_status", py_round(ms)),
                None => Value::Null,
            },
        );
        Ok(out)
    }
}

/// `for x in v`.
fn py_iter(v: &Value) -> R<Vec<Value>> {
    match v {
        Value::List(items) => Ok(items.clone()),
        Value::Dict(items) => Ok(items.iter().map(|(k, _)| Value::Str(k.clone())).collect()),
        Value::Str(t) => Ok(t.iter().map(|c| Value::Str(vec![*c])).collect()),
        other => err(
            "TypeError",
            format!("'{}' object is not iterable", type_name(other)),
        ),
    }
}

struct Cli {
    target: Value,
}

/// `shlex.quote(s)`.
fn shlex_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_string();
    }
    let safe = text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// `part.format(**fill)` for the placeholder fields roomctl documents.
fn format_fill(part: &str, fill: &[(&str, String)]) -> R<String> {
    let mut out = String::new();
    let mut chars = part.chars().peekable();
    let mut auto = 0usize;
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '}' => return err("ValueError", "Single '}' encountered in format string"),
            '{' => {
                let mut field = String::new();
                let mut closed = false;
                for d in chars.by_ref() {
                    if d == '}' {
                        closed = true;
                        break;
                    }
                    field.push(d);
                }
                if !closed {
                    return err(
                        "ValueError",
                        if field.is_empty() {
                            "Single '{' encountered in format string"
                        } else {
                            "expected '}' before end of string"
                        },
                    );
                }
                let name = field.split(['!', ':', '.', '[']).next().unwrap_or("");
                if name.is_empty() || name.chars().all(|ch| ch.is_ascii_digit()) {
                    let n = if name.is_empty() {
                        auto += 1;
                        auto - 1
                    } else {
                        name.parse().unwrap_or(0)
                    };
                    return err(
                        "IndexError",
                        format!("Replacement index {n} out of range for positional args tuple"),
                    );
                }
                match fill.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => return err("KeyError", repr_str(&str_of(name))),
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn command_parts(target: &Value) -> R<Vec<Value>> {
    py_iter(&index(target, "command")?)
}

fn decode_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

static SPAWN_LOCK: Mutex<()> = Mutex::new(());

impl Cli {
    fn probe(&self) -> R<Value> {
        let command = index(&self.target, "command")?;
        let first = match &command {
            Value::List(items) => items
                .first()
                .cloned()
                .ok_or_else(|| Fail::Py(PyErr::new("IndexError", "list index out of range")))?,
            Value::Str(t) => t
                .first()
                .map(|c| Value::Str(vec![*c]))
                .ok_or_else(|| Fail::Py(PyErr::new("IndexError", "string index out of range")))?,
            other => {
                return err(
                    "TypeError",
                    format!("'{}' object is not subscriptable", type_name(other)),
                )
            }
        };
        let path = py_str(&first);
        let exists = std::fs::metadata(&path).is_ok();
        let reachable = exists && {
            let c = std::ffi::CString::new(path.clone()).unwrap_or_default();
            // SAFETY: access() on an owned C string.
            unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
        };
        Ok(obj(vec![
            ("driver", s("cli")),
            ("command", command),
            ("reachable", Value::Bool(reachable)),
        ]))
    }

    fn play(&self, ctx: &mut PlayContext) -> R<Value> {
        let parts = command_parts(&self.target)?;
        let mut wav_path: Option<String> = None;
        let mut has_wav = false;
        for part in &parts {
            if py_contains(part, &s("{wav}"))? {
                has_wav = true;
                break;
            }
        }
        if has_wav {
            use std::os::unix::fs::OpenOptionsExt as _;
            let dir = &paths().state_dir;
            mkdirs(dir)?;
            let path = join(dir, &format!("cli-{}.wav", token_hex(4)?));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .and_then(|mut f| f.write_all(&ctx.wav))
                .map_err(|e| os_err_file(&e, &path))?;
            wav_path = Some(path);
        }
        let fill: Vec<(&str, String)> = vec![
            ("url", ctx.url.clone()),
            ("room", ctx.room.clone()),
            ("text", ctx.text.clone().unwrap_or_default()),
            ("wav", wav_path.clone().unwrap_or_default()),
            ("audible_ms", py_round(ctx.audible_ms).to_string()),
            ("volume", ctx.volume.to_string()),
        ];
        let mut argv: Vec<String> = Vec::new();
        for part in &parts {
            let Some(text) = as_str(part) else {
                return Err(no_attr(part, "format"));
            };
            argv.push(format_fill(&text, &fill)?);
        }
        ctx.t_call = now_ms();
        let audible_s = if ctx.audible_ms.is_finite() && ctx.audible_ms > 0.0 {
            ctx.audible_ms / 1000.0
        } else {
            0.0
        };
        let settle_s = if ctx.settle_s.is_finite() && ctx.settle_s >= 0.0 {
            ctx.settle_s
        } else {
            0.0
        };
        let timeout = audible_s + settle_s + 30.0;
        let run = run_capture(&argv, timeout);
        if let Some(path) = &wav_path {
            best_effort::remove_file(path);
        }
        let (code, stdout, stderr) = run?;
        let tail: String = {
            let chars: Vec<char> = stderr.chars().collect();
            chars[chars.len().saturating_sub(400)..].iter().collect()
        };
        let mut out = obj(vec![
            (
                "argv",
                Value::List(argv.iter().map(|a| s(&shlex_quote(a))).collect()),
            ),
            ("exit", Value::int(i64::from(code))),
            ("stderr", s(&tail)),
        ]);
        let mut ack_ms: Option<f64> = None;
        for line in splitlines(&stdout) {
            let Ok(row) = pyjson::loads(&str_of(&line)) else {
                continue;
            };
            if matches!(row, Value::Dict(_)) && row.get("ack_ms").is_some() {
                ack_ms = Some(py_float_of(&index(&row, "ack_ms")?)?);
                set(&mut out, "cli_receipt", row);
            }
        }
        if code == 0 {
            let (source, detail, ms) = match ack_ms {
                Some(v) => ("measured", "cli_receipt", py_round(v)),
                None => ("estimated", "cli_exit", py_round(now_ms() - ctx.t_call)),
            };
            set(&mut out, "ack", ack(source, detail, ms));
        } else {
            set(&mut out, "ack", Value::Null);
        }
        Ok(out)
    }
}

/// `subprocess.run(argv, capture_output=True, text=True, timeout=…)`:
/// (returncode, stdout, stderr), a negative code for a signal.
fn run_capture(argv: &[String], timeout: f64) -> R<(i32, String, String)> {
    use std::os::unix::process::ExitStatusExt;
    let Some(program) = argv.first() else {
        return err("IndexError", "list index out of range");
    };
    let child = {
        let _guard = SPAWN_LOCK.lock().expect("spawn lock");
        std::process::Command::new(program)
            .args(&argv[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
    };
    let mut child = child.map_err(|e| os_err_file(&e, program))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_t = std::thread::spawn(move || byte_range::drain_pipe(stdout));
    let err_t = std::thread::spawn(move || byte_range::drain_pipe(stderr));
    let effective_timeout = if timeout.is_finite() && timeout > 0.0 {
        timeout
    } else {
        120.0
    };
    let started = std::time::Instant::now();
    let status = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        if started.elapsed().as_secs_f64() > effective_timeout {
            child.kill().told("stop the child");
            child.wait().told("reap the child");
            best_effort::joined(out_t);
            best_effort::joined(err_t);
            let shown: Vec<String> = argv.iter().map(|a| repr_str(&str_of(a))).collect();
            return Err(Fail::Py(PyErr::in_module(
                "subprocess",
                "TimeoutExpired",
                format!(
                    "Command '[{}]' timed out after {} seconds",
                    shown.join(", "),
                    fstr_float(effective_timeout)
                ),
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let out = out_t.join().unwrap_or_default();
    let errs = err_t.join().unwrap_or_default();
    let code = status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(0));
    Ok((code, decode_text(&out), decode_text(&errs)))
}

enum Driver {
    Ha(Ha),
    Alexa(Alexa),
    Upnp(Upnp),
    Sonos(Sonos),
    Cli(Cli),
    Satellite(satellite::Satellite),
}

const DRIVER_NAMES: [&str; 6] = ["alexa", "cli", "ha", "satellite", "sonos_clip", "upnp"];

impl Driver {
    fn name(&self) -> &'static str {
        match self {
            Driver::Ha(_) => "ha",
            Driver::Alexa(_) => "alexa",
            Driver::Upnp(_) => "upnp",
            Driver::Sonos(_) => "sonos_clip",
            Driver::Cli(_) => "cli",
            Driver::Satellite(_) => "satellite",
        }
    }

    fn probe(&mut self) -> R<Value> {
        match self {
            Driver::Ha(d) => d.probe("ha"),
            Driver::Alexa(d) => d.probe(),
            Driver::Upnp(d) => d.probe(),
            Driver::Sonos(d) => d.probe(),
            Driver::Cli(d) => d.probe(),
            Driver::Satellite(d) => d.probe(),
        }
    }

    fn transport(&mut self, verb: &str) -> R<Value> {
        match self {
            Driver::Ha(d) => d.transport(verb),
            Driver::Alexa(d) => d.ha.transport(verb),
            Driver::Upnp(d) => d.transport(verb),
            other => err(
                "NotImplementedError",
                format!("driver {} cannot {verb}", other.name()),
            ),
        }
    }

    fn play(&mut self, ctx: &mut PlayContext, server: &net::UrlServer) -> R<Value> {
        match self {
            Driver::Ha(d) => d.play(ctx),
            Driver::Alexa(_) => err(
                "RuntimeError",
                "an Echo room speaks text only (roomctl speak); it cannot play a clip",
            ),
            Driver::Upnp(d) => d.play(ctx, server),
            Driver::Sonos(d) => d.play(ctx),
            Driver::Cli(d) => d.play(ctx),
            Driver::Satellite(d) => d.play(ctx, server),
        }
    }
}

fn driver_name(target: &Value) -> R<Value> {
    get_or(target, "driver", s("ha"))
}

fn make_driver(target: &Value) -> R<Driver> {
    let name = driver_name(target)?;
    hashable(&name)?;
    let known = as_str(&name).filter(|n| DRIVER_NAMES.contains(&n.as_str()));
    let Some(known) = known else {
        return Err(exit_json(obj(vec![
            ("ok", Value::Bool(false)),
            ("error", s(&format!("unknown driver {}", repr(&name)))),
            (
                "drivers",
                Value::List(DRIVER_NAMES.iter().map(|n| s(n)).collect()),
            ),
        ])));
    };
    Ok(match known.as_str() {
        "ha" => Driver::Ha(Ha::new(target)?),
        "alexa" => Driver::Alexa(Alexa::new(target)?),
        "upnp" => Driver::Upnp(Upnp::new(target)?),
        "sonos_clip" => Driver::Sonos(Sonos::new(target)?),
        "satellite" => Driver::Satellite(satellite::Satellite::new(target)?),
        _ => Driver::Cli(Cli {
            target: target.clone(),
        }),
    })
}

fn is_text_only(target: &Value) -> R<bool> {
    let name = driver_name(target)?;
    hashable(&name)?;
    Ok(py_eq(&name, &s("alexa")))
}

// ---------------------------------------------------------------- commands

struct Out {
    stdout: Vec<u8>,
    /// v2: keep the receipt for the envelope instead of printing it.
    capture: bool,
    last: Option<(Value, i32)>,
}

impl Out {
    fn emit(&mut self, receipt: &Value, code: i32) -> i32 {
        if self.capture {
            self.last = Some((receipt.clone(), code));
            return code;
        }
        let compact = env("ROOMCTL_COMPACT").is_some_and(|v| !v.is_empty());
        let text = pyjson::dumps(receipt, if compact { None } else { Some(1) });
        self.stdout.extend_from_slice(text.as_bytes());
        self.stdout.push(b'\n');
        code
    }
}

fn write_receipt(receipt: &Value) -> R<()> {
    let dir = &paths().state_dir;
    mkdirs(dir)?;
    let path = join(dir, "receipts.jsonl");
    let mut file = byte_range::open_append_0600(&path).map_err(|e| os_err_file(&e, &path))?;
    let line = pyjson::dumps(receipt, None) + "\n";
    file.write_all(line.as_bytes())
        .map_err(|e| os_err_file(&e, &path))?;
    Ok(())
}

fn without_command(target: &Value) -> Value {
    match target {
        Value::Dict(items) => Value::Dict(
            items
                .iter()
                .filter(|(k, _)| *k != str_of("command"))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

fn named(e: &PyErr) -> Value {
    s(&e.named())
}

fn cmd_init(args: &Args, out: &mut Out) -> R<i32> {
    let path = &paths().rooms_file;
    if std::fs::metadata(path).is_ok() && !args.force {
        return Ok(out.emit(
            &obj(vec![
                ("ok", Value::Bool(false)),
                (
                    "error",
                    s(&format!("{path} exists (use --force to overwrite)")),
                ),
            ]),
            2,
        ));
    }
    mkdirs(&parent(path))?;
    let defaults = default_rooms();
    let text = pyjson::dumps(&defaults, Some(2)) + "\n";
    std::fs::write(path, text).map_err(|e| os_err_file(&e, path))?;
    let rooms = sorted_keys(defaults.get("targets").unwrap_or(&Value::Null));
    Ok(out.emit(
        &obj(vec![
            ("ok", Value::Bool(true)),
            ("wrote", s(path)),
            ("rooms", rooms),
        ]),
        0,
    ))
}

fn cmd_list(out: &mut Out) -> R<i32> {
    let rooms = load_rooms()?;
    let targets = index(&rooms, "targets")?;
    let Value::Dict(items) = &targets else {
        return Err(no_attr(&targets, "items"));
    };
    let mut sorted: Vec<(Vec<u32>, Value)> = items.clone();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut listing = Vec::new();
    for (name, t) in sorted {
        let Value::Dict(fields) = &t else {
            return Err(no_attr(&t, "items"));
        };
        let mut row = obj(vec![("room", Value::Str(name.clone()))]);
        for (k, v) in fields {
            if *k != str_of("command") {
                set(&mut row, &lossy(k), v.clone());
            }
        }
        if let Some(refused) = room_refusal(&Value::Str(name), &t)? {
            set(&mut row, "refused", s(refused));
        }
        listing.push(row);
    }
    Ok(out.emit(
        &obj(vec![
            ("ok", Value::Bool(true)),
            ("rooms", Value::List(listing)),
            ("aliases", index(&rooms, "aliases")?),
            (
                "drivers",
                Value::List(DRIVER_NAMES.iter().map(|n| s(n)).collect()),
            ),
        ]),
        0,
    ))
}

fn cmd_probe(args: &Args, out: &mut Out) -> R<i32> {
    let rooms = load_rooms()?;
    let (room, target) = resolve_room(&rooms, args.room.as_deref().unwrap_or(""))?;
    let result = satellite::dispatch_probe(&rooms, &target);
    match result {
        Ok(result) => {
            let mut receipt = obj(vec![("ok", Value::Bool(true)), ("room", s(&room))]);
            update(&mut receipt, &result);
            Ok(out.emit(&receipt, 0))
        }
        Err(Fail::Py(e)) => Ok(out.emit(
            &obj(vec![
                ("ok", Value::Bool(false)),
                ("room", s(&room)),
                ("driver", get(&target, "driver")?.unwrap_or(Value::Null)),
                ("error", named(&e)),
            ]),
            3,
        )),
        Err(exit) => Err(exit),
    }
}

/// `UrlServer(rooms["url_server"])`.
fn url_server(rooms: &Value) -> R<net::UrlServer> {
    let cfg = index(rooms, "url_server")?;
    let bind = get_or(&cfg, "bind", s("0.0.0.0"))?;
    let advertise = get_or(&cfg, "advertise", bind.clone())?;
    let port = py_int_of(&get_or(&cfg, "port", Value::int(8861))?)?;
    let ttl_s = py_float_of(&get_or(&cfg, "ttl_s", Value::int(60))?)?;
    let strict = get_or(&cfg, "strict_single_fetch", Value::Bool(true))?.truthy();
    let Some(bind_s) = as_str(&bind) else {
        return err(
            "TypeError",
            format!("str, bytes or bytearray expected, not {}", type_name(&bind)),
        );
    };
    let Ok(port) = u16::try_from(port) else {
        return Err(Fail::Py(PyErr::new(
            "OverflowError",
            "bind(): port must be 0-65535.",
        )));
    };
    Ok(net::UrlServer::start(
        &bind_s,
        &py_str(&advertise),
        port,
        ttl_s,
        strict,
    )?)
}

fn fetch_summary(server: &net::UrlServer, t_call: f64) -> Value {
    let (first, done, rows) = server.fetch_summary(t_call);
    let rows = rows
        .into_iter()
        .map(|r| {
            let mut row = obj(vec![
                ("method", s(&r.method)),
                ("path", s(&r.path)),
                ("peer", s(&r.peer)),
                ("ua", s(&r.ua)),
                ("range", opt_str(r.range.clone())),
                ("status", Value::int(i64::from(r.status))),
            ]);
            if let Some(b) = r.bytes {
                set(&mut row, "bytes", Value::int(b as i64));
            }
            if let Some((stream, error)) = &r.stream {
                set(&mut row, "stream", Value::Bool(*stream));
                set(&mut row, "error", opt_str(error.clone()));
            } else if let Some(e) = &r.error {
                set(&mut row, "error", s(e));
            }
            set(&mut row, "at_ms", Value::int(py_round(r.t_ms)));
            row
        })
        .collect();
    obj(vec![
        ("fetch_first_get_ms", first.map_or(Value::Null, Value::int)),
        ("fetch_complete_ms", done.map_or(Value::Null, Value::int)),
        ("fetch_requests", Value::List(rows)),
    ])
}

fn owner_of(args: &Args) -> String {
    match &args.owner {
        Some(o) if !o.is_empty() => o.clone(),
        _ => "roomctl".to_string(),
    }
}

/// `perform(...)`: publish the clip, drive the player, write the receipt.
#[allow(
    clippy::too_many_arguments,
    reason = "the Python original's perform(...), the same parameters"
)]
fn perform(
    args: &Args,
    rooms: &Value,
    room: &str,
    target: &Value,
    wav: Vec<u8>,
    text: Option<String>,
    mut receipt: Value,
    out: &mut Out,
) -> R<i32> {
    let (rate, _channels, audible_ms) = wav_info(&wav)?;
    set(&mut receipt, "wav_rate", Value::int(rate));
    set(&mut receipt, "wav_bytes", Value::int(wav.len() as i64));
    set(
        &mut receipt,
        "audible_ms_estimate",
        Value::int(py_round(audible_ms)),
    );
    let owner = owner_of(args);
    let mut server = url_server(rooms)?;
    let mut driver = make_driver(target)?;
    let mut ctx = PlayContext::new(room, target, wav, audible_ms, text, args.settle_s)?;
    let wav = ctx.wav.clone();
    let (playback_id, url) = server.publish(&owner, wav)?;
    ctx.url = url.clone();
    set(&mut receipt, "playback_id", s(&playback_id));
    set(&mut receipt, "url", s(&url));
    set(&mut receipt, "driver", s(driver.name()));
    if args.dry_run {
        set(&mut receipt, "ok", Value::Bool(true));
        set(&mut receipt, "dry_run", Value::Bool(true));
        server.close();
        return Ok(out.emit(&receipt, 0));
    }
    let code = match satellite::dispatch_play(rooms, target, &mut driver, &mut ctx, &server) {
        Ok(result) => {
            update(&mut receipt, &result);
            update(&mut receipt, &fetch_summary(&server, ctx.t_call));
            let mut acked = result.get("ack").cloned().unwrap_or(Value::Null);
            if matches!(acked, Value::Null) {
                if let Some(Value::Int(done)) = receipt.get("fetch_complete_ms").cloned() {
                    let done: f64 = done.parse().unwrap_or(0.0);
                    acked = ack(
                        "estimated",
                        "fetch_complete_plus_audible_estimate",
                        py_round(done + audible_ms),
                    );
                }
            }
            let ok = !matches!(acked, Value::Null);
            set(&mut receipt, "ack", acked);
            set(&mut receipt, "ok", Value::Bool(ok));
            // An unacked upnp play the renderer never fetched
            // says so.
            if !ok && driver.name() == "upnp" {
                let host = get(target, "host")?.map(|h| py_str(&h)).unwrap_or_default();
                if !renderer_fetched(&server.fetch_summary(ctx.t_call).2, &host) {
                    let waited =
                        (ctx.deadline() - ctx.t_call).max(ctx.audible_ms + NO_FETCH_GRACE_MS);
                    set(&mut receipt, "reason", s(RENDERER_DID_NOT_FETCH));
                    set(
                        &mut receipt,
                        "error",
                        s(&format!(
                            "the renderer did not fetch the clip within {} ms",
                            py_round(waited)
                        )),
                    );
                }
            }
            if ok {
                0
            } else {
                1
            }
        }
        Err(Fail::Py(e)) => {
            sonos_find::set_play_failure(&mut receipt, room, &e);
            3
        }
        Err(exit) => {
            server.close();
            return Err(exit);
        }
    };
    server.close();
    write_receipt(&receipt)?;
    Ok(out.emit(&receipt, code))
}

/// `perform_text(...)`: an Echo speaks the text in Alexa's voice.
fn perform_text(
    args: &Args,
    target: &Value,
    text: &str,
    mut receipt: Value,
    out: &mut Out,
) -> R<i32> {
    set(&mut receipt, "voice", s("alexa"));
    set(
        &mut receipt,
        "driver",
        get(target, "driver")?.unwrap_or(Value::Null),
    );
    if let Some(v) = args.voice.as_ref().filter(|v| !v.is_empty()) {
        set(&mut receipt, "voice_ignored", s(v));
    }
    let attempt = (|| -> R<Option<Value>> {
        let driver = make_driver(target)?;
        let Driver::Alexa(alexa) = driver else {
            return err("AttributeError", "object has no attribute 'notify_service'");
        };
        if args.dry_run {
            set(&mut receipt, "ok", Value::Bool(true));
            set(&mut receipt, "dry_run", Value::Bool(true));
            set(
                &mut receipt,
                "notify",
                s(&format!("notify.{}", alexa.notify_service)),
            );
            return Ok(None);
        }
        Ok(Some(alexa.say(text)?))
    })();
    let code = match attempt {
        Ok(None) => return Ok(out.emit(&receipt, 0)),
        Ok(Some(result)) => {
            update(&mut receipt, &result);
            let ok = !matches!(result.get("ack"), None | Some(Value::Null));
            set(&mut receipt, "ok", Value::Bool(ok));
            if ok {
                0
            } else {
                1
            }
        }
        Err(Fail::Py(e)) => {
            set(&mut receipt, "ok", Value::Bool(false));
            set(&mut receipt, "error", named(&e));
            3
        }
        Err(exit) => return Err(exit),
    };
    write_receipt(&receipt)?;
    Ok(out.emit(&receipt, code))
}

fn cmd_speak(args: &Args, out: &mut Out) -> R<i32> {
    let rooms = load_rooms()?;
    let (room, target) = resolve_room(&rooms, args.room.as_deref().unwrap_or(""))?;
    let text = py_strip(args.text.as_deref().unwrap_or(""));
    if text.is_empty() {
        return Ok(out.emit(
            &obj(vec![("ok", Value::Bool(false)), ("error", s("empty text"))]),
            2,
        ));
    }
    if let Some(refusal) = satellite::preflight_speak(&room, &target, &text)? {
        return Ok(out.emit(&refusal, 2));
    }
    let target = match clip_volume::resolve(
        &room,
        &target,
        args.volume,
        args.base_volume,
        args.clamp_volume,
        args.quiet,
    ) {
        Ok(target) => target,
        Err(refusal) => return Ok(out.emit(&refusal, 2)), // Over the room's max_volume
    };
    let receipt = obj(vec![
        ("ts", s(&stamp())),
        ("command", s("speak")),
        ("room", s(&room)),
        ("target", without_command(&target)),
        ("text_chars", Value::int(text.chars().count() as i64)),
    ]);
    let t0 = now_ms();
    if is_text_only(&target)? {
        return perform_text(args, &target, &text, receipt, out);
    }
    let tts = index(&rooms, "tts")?;
    let voice = match args.voice.as_ref().filter(|v| !v.is_empty()) {
        Some(v) => s(v),
        None => get_or(&tts, "voice", s("operator"))?,
    };
    render::configure_line_stall(&tts)?; // A voice silent mid-line ends the line
    render::configure_first_byte(&tts)?; // A voice that never starts ends it too
    if speak_stream::wanted(args.stream, &target)? {
        return speak_stream::perform(args, &rooms, &room, &target, &text, &voice, receipt, out);
    }
    let mut receipt = receipt;
    let server = index(&tts, "server")?;
    let mood = args.mood.as_deref();
    let (pcm, voice) = match render::render(&py_str(&server), &text, &voice, mood, &mut receipt) {
        Ok(rendered) => rendered,
        Err(e) if e.is_oserror() => {
            set(&mut receipt, "ok", Value::Bool(false));
            if let Some(reason) = render_once::stall_reason(&e) {
                set(&mut receipt, "reason", s(reason));
            }
            set(
                &mut receipt,
                "error",
                s(&format!("render failed: {}", e.msg)),
            );
            return Ok(out.emit(&receipt, 3));
        }
        Err(e) => return Err(Fail::Py(e)),
    };
    set(&mut receipt, "voice", voice.clone());
    set(&mut receipt, "render_ms", ms_since(t0));
    set(&mut receipt, "pcm_bytes", Value::int(pcm.len() as i64));
    if (pcm.len() as i64) < TTS_RATE / 5 * 2 {
        if pcm.is_empty() {
            set(&mut receipt, "reason", s(render::TTS_RENDER_EMPTY));
        }
        set(&mut receipt, "ok", Value::Bool(false));
        set(
            &mut receipt,
            "error",
            s(&format!("render too short ({} bytes)", pcm.len())),
        );
        return Ok(out.emit(&receipt, 3));
    }
    let tts_rate = get_or(&tts, "wav_rate", Value::int(48_000))?;
    let out_rate = py_int_of(&get_or(&target, "wav_rate", tts_rate)?)?;
    let pcm = speech_level::room_pcm(&pcm, speech_level::gain_db(&tts), out_rate == 48_000);
    let wav = to_wav(&pcm, out_rate);
    perform(args, &rooms, &room, &target, wav, Some(text), receipt, out)
}

fn cmd_transport(args: &Args, out: &mut Out) -> R<i32> {
    let verb = args.command.word();
    let rooms = load_rooms()?;
    let (room, target) = resolve_room(&rooms, args.room.as_deref().unwrap_or(""))?;
    let mut receipt = obj(vec![
        ("ts", s(&stamp())),
        ("command", s(verb)),
        ("room", s(&room)),
        ("driver", driver_name(&target)?),
    ]);
    if let Some(refused) = room_refusal(&s(&room), &target)? {
        set(&mut receipt, "ok", Value::Bool(false));
        set(&mut receipt, "error", s(refused));
        return Ok(out.emit(&receipt, 2));
    }
    match make_driver(&target).and_then(|mut d| d.transport(verb)) {
        Ok(result) => update(&mut receipt, &result),
        Err(Fail::Py(e)) if e.name == "NotImplementedError" => {
            set(&mut receipt, "ok", Value::Bool(false));
            set(&mut receipt, "error", s(&e.msg));
            return Ok(out.emit(&receipt, 2));
        }
        Err(Fail::Py(e)) if e.is_oserror() || e.name == "RuntimeError" => {
            set(&mut receipt, "ok", Value::Bool(false));
            set(
                &mut receipt,
                "error",
                s(&format!("{verb} failed: {}", e.msg)),
            );
            return Ok(out.emit(&receipt, 3));
        }
        Err(other) => return Err(other),
    }
    set(&mut receipt, "ok", Value::Bool(true));
    write_receipt(&receipt)?;
    Ok(out.emit(&receipt, 0))
}

fn cmd_play(args: &Args, out: &mut Out) -> R<i32> {
    let rooms = load_rooms()?;
    let (room, target) = resolve_room(&rooms, args.room.as_deref().unwrap_or(""))?;
    if is_text_only(&target)? {
        return Ok(out.emit(
            &obj(vec![
                ("ok", Value::Bool(false)),
                ("room", s(&room)),
                ("driver", get(&target, "driver")?.unwrap_or(Value::Null)),
                (
                    "error",
                    s(&format!("{room} speaks text only; use roomctl speak")),
                ),
            ]),
            2,
        ));
    }
    let wav_arg = args.wav.clone().unwrap_or_default();
    let path = pure_path(&wav_arg);
    let wav = byte_range::read_regular_bounded(&path, byte_range::MAX_WAV_BYTES, true)
        .map_err(|e| os_err_file(&e, &path))?;
    let target = match clip_volume::resolve(
        &room,
        &target,
        args.volume,
        args.base_volume,
        args.clamp_volume,
        args.quiet,
    ) {
        Ok(target) => target,
        Err(refusal) => return Ok(out.emit(&refusal, 2)), // Over the room's max_volume
    };
    let receipt = obj(vec![
        ("ts", s(&stamp())),
        ("command", s("play")),
        ("room", s(&room)),
        ("target", without_command(&target)),
        ("wav", s(&wav_arg)),
    ]);
    perform(
        args,
        &rooms,
        &room,
        &target,
        wav,
        Some(stem(&wav_arg)),
        receipt,
        out,
    )
}

// ---------------------------------------------------------------- main

struct Run {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// One envelope as `emit` prints a receipt (`indent=1`, one line with `ROOMCTL_COMPACT`).
fn printed(value: &Value) -> Vec<u8> {
    let compact = env("ROOMCTL_COMPACT").is_some_and(|v| !v.is_empty());
    let mut text = pyjson::dumps(value, if compact { None } else { Some(1) });
    text.push('\n');
    text.into_bytes()
}

fn traceback(e: &PyErr) -> Vec<u8> {
    format!(
        "Traceback (most recent call last):\n  (roomctl port: no Python frames)\n{}\n",
        e.last_line()
    )
    .into_bytes()
}

fn run(argv: &[String]) -> Run {
    let crash = |e: &PyErr, stdout: Vec<u8>| Run {
        code: 1,
        stdout,
        stderr: traceback(e),
    };
    // module import: the paths, the hermetic settings
    let rooms_file = match env("VULPINE_ROOMS_FILE") {
        Some(p) => pure_path(&p),
        None => join(&dir_str(&home(), Root::Config), "rooms.json"),
    };
    PATHS.get_or_init(|| Paths {
        env_file: join(&dir_str(&home(), Root::Config), "room-speaker.env"),
        rooms_file,
        state_dir: join(&dir_str(&home(), Root::State), "room-speaker"),
    });
    let fixed_raw = env("VULPINE_ROOMCTL_FIXED_TIME_MS").filter(|v| !v.is_empty());
    let fixed_time = match &fixed_raw {
        Some(v) => match py_int_of(&s(v)) {
            Ok(n) => Some(n),
            Err(Fail::Py(e)) => return crash(&e, Vec::new()),
            Err(Fail::Exit(_)) => None,
        },
        None => None,
    };
    if let Some(ms) = fixed_time {
        *VIRTUAL_MS.lock().expect("clock lock") = Some(ms as f64);
    }
    HERMETIC.get_or_init(|| Hermetic {
        fixed_time,
        fixed_token: env("VULPINE_ROOMCTL_FIXED_TOKEN"),
        ssdp_target: env("VULPINE_ROOMCTL_SSDP_ADDR").filter(|v| !v.is_empty()),
        sonos_ws_port: env("VULPINE_ROOMCTL_SONOS_WS_PORT").and_then(|v| v.parse().ok()),
    });
    load_env_file(&paths().env_file);
    let started = now_ms();
    let (argv, full_output) = match envelope::split_surface(argv) {
        Ok(found) => found,
        Err(message) => {
            return Run {
                code: 2,
                stdout: Vec::new(),
                stderr: format!("{}roomctl: error: {message}\n", help::TOP_USAGE).into_bytes(),
            }
        }
    };
    // A Rust-only verb family with its own parser (the argparse port keeps the script's choices)
    if argv.first().is_some_and(|w| w == "ambience") {
        let out = ambience::run(&argv[1..], full_output, started);
        let (code, stdout, stderr) = (out.code, out.stdout, out.stderr);
        return Run {
            code,
            stdout,
            stderr,
        };
    }
    if argv.first().is_some_and(|w| w == "calibrate") {
        return calibrate::run(&argv[1..]); // The room's clip levels, heard by the operator
    }
    if argv.first().is_some_and(|w| w == "render") {
        return render_verb::run(&argv[1..], full_output, started); // A phone room's speech
    }
    let word = envelope::command_word(&argv);
    let args = match argparse::parse(&argv) {
        Ok(args) => args,
        Err(exit) if full_output && exit.code == 2 => {
            let v2 = envelope::wrap_usage(&word, &exit.stderr, now_ms() - started);
            return Run {
                code: exit.code,
                stdout: printed(&v2),
                stderr: exit.stderr.into_bytes(),
            };
        }
        Err(exit) => {
            return Run {
                code: exit.code,
                stdout: exit.stdout.into_bytes(),
                stderr: exit.stderr.into_bytes(),
            }
        }
    };
    let mut out = Out {
        stdout: Vec::new(),
        capture: full_output,
        last: None,
    };
    let result = match args.command {
        Command::Init => cmd_init(&args, &mut out),
        Command::List => cmd_list(&mut out),
        Command::Probe => cmd_probe(&args, &mut out),
        Command::Discover => discover::cmd_discover(&args, &mut out),
        Command::Pause | Command::Resume => cmd_transport(&args, &mut out),
        Command::Speak => cmd_speak(&args, &mut out),
        Command::Play => cmd_play(&args, &mut out),
    };
    if full_output {
        let word = args.command.word();
        let ms = now_ms() - started;
        return match result {
            Ok(code) => Run {
                code,
                stdout: out
                    .last
                    .map(|(receipt, c)| printed(&envelope::wrap(word, &receipt, c, ms)))
                    .unwrap_or_default(),
                stderr: Vec::new(),
            },
            Err(Fail::Exit(text)) => Run {
                code: 1,
                stdout: printed(&envelope::wrap_exit(word, &text, ms)),
                stderr: Vec::new(),
            },
            Err(Fail::Py(e)) => Run {
                code: 1,
                stdout: printed(&envelope::wrap_crash(word, &e.last_line(), ms)),
                stderr: traceback(&e),
            },
        };
    }
    match result {
        Ok(code) => Run {
            code,
            stdout: out.stdout,
            stderr: Vec::new(),
        },
        Err(Fail::Exit(text)) => Run {
            code: 1,
            stdout: out.stdout,
            stderr: format!("{text}\n").into_bytes(),
        },
        Err(Fail::Py(e)) => crash(&e, out.stdout),
    }
}

fn main() {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // A rooms file or a device reply may nest deep, so the port runs on a deep stack
    let worker = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run(&argv));
    let out = match worker.map(|handle| handle.join()) {
        Ok(Ok(out)) => out,
        _ => Run {
            code: 1,
            stdout: Vec::new(),
            stderr: b"roomctl: internal error\n".to_vec(),
        },
    };
    std::process::exit(best_effort::report(&out.stdout, &out.stderr, out.code));
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
