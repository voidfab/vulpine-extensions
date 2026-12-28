//! `describe`: one camera's frame to one spoken sentence (`look`), a Ring device's cached event frame
//! (`look_ring`), the next live camera at a named place when the first is stalled (`look_place`) and the
//! every-camera sweep (`sweep`).

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use vulpine_home::net::{b64, file_err, PyErr};
use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::camera::{place_of, ring_frame, Env};
use crate::hops::{self, hop_failure, Frigate};
use crate::text::{camera_number, capitalize, fmt_g, place_words, spoken_sentence};
use crate::{caught, cut, field, s, vstr, Ctx, Py};
use vulpine_helper_support::best_effort;

/// What `look` is asked: the question, the hop timeout and the frame's size.
pub struct Ask<'a> {
    pub question: &'a str,
    pub timeout: f64,
    pub height: &'a str,
    pub max_tokens: &'a str,
}

/// `build_chat_request(...)`.
pub fn build_chat_request(
    model: &str,
    ask: &Ask,
    place: &Value,
    jpeg: &[u8],
    frame_note: Option<&str>,
) -> Value {
    let what = match frame_note {
        Some(note) => note.to_string(),
        None if place.truthy() => {
            format!("This is the current frame from the {} camera.", vstr(place))
        }
        None => "This is the current frame.".to_string(),
    };
    let prompt = format!("{what} {}", ask.question);
    let image_url = format!("data:image/jpeg;base64,{}", b64(jpeg));
    py::dict(vec![
        ("model", s(model)),
        ("max_tokens", Value::Int(ask.max_tokens.to_string())),
        ("temperature", Value::Float(0.1)),
        (
            "messages",
            Value::List(vec![
                py::dict(vec![
                    ("role", s("system")),
                    ("content", s(crate::SYSTEM_PROMPT)),
                ]),
                py::dict(vec![
                    ("role", s("user")),
                    (
                        "content",
                        Value::List(vec![
                            py::dict(vec![("type", s("text")), ("text", s(&prompt))]),
                            py::dict(vec![
                                ("type", s("image_url")),
                                ("image_url", py::dict(vec![("url", s(&image_url))])),
                            ]),
                        ]),
                    ),
                ]),
            ]),
        ),
    ])
}

/// `x[0]` of a truthy value, with the error Python raises for a type that has no index 0.
pub fn first(value: &Value) -> Py<Value> {
    match value {
        Value::List(items) => items
            .first()
            .cloned()
            .ok_or_else(|| PyErr::new("IndexError", "list index out of range")),
        Value::Str(text) => text
            .first()
            .copied()
            .map(|c| Value::Str(vec![c]))
            .ok_or_else(|| PyErr::new("IndexError", "string index out of range")),
        Value::Dict(_) => Err(PyErr::new("KeyError", "0")),
        other => Err(PyErr::new(
            "TypeError",
            format!("'{}' object is not subscriptable", other.type_name()),
        )),
    }
}

/// `parse_chat_reply(reply)`: the first choice's text, or `None`.
pub fn parse_chat_reply(reply: &Value) -> Py<Option<Vec<u32>>> {
    let Some(choices) = py::get(reply, "choices")?.filter(|c| c.truthy()) else {
        return Ok(None);
    };
    let choice = first(choices)?;
    let message = py::or_dict(py::get(&choice, "message")?);
    let content = py::get(&message, "content")?.cloned();
    match content {
        Some(Value::Str(text)) => Ok(Some(text)),
        Some(Value::List(parts)) => {
            let mut joined: Vec<u32> = Vec::new();
            let dicts = parts.iter().filter(|p| matches!(p, Value::Dict(_)));
            for (item, part) in dicts.enumerate() {
                let text = part.get("text").cloned().unwrap_or(Value::Str(Vec::new()));
                let Value::Str(text) = text else {
                    return Err(PyErr::new(
                        "TypeError",
                        format!(
                            "sequence item {item}: expected str instance, {} found",
                            text.type_name()
                        ),
                    ));
                };
                if item > 0 {
                    joined.push(0x20);
                }
                joined.extend(text);
            }
            Ok(Some(joined))
        }
        _ => Ok(None),
    }
}

/// `describe_frame(...)`: (the raw text, the reply).
pub fn describe_frame(
    env: &Env,
    ask: &Ask,
    place: &Value,
    jpeg: &[u8],
    frame_note: Option<&str>,
) -> Py<(Vec<u32>, Value)> {
    let model = env.get_or("VISION_MODEL", "default");
    let body = build_chat_request(model, ask, place, jpeg, frame_note);
    let url = env.get_or("VISION_URL", crate::DEFAULT_VISION_URL);
    let reply = hops::chat(url, &body, env.get("VISION_API_KEY"), ask.timeout * 6.0)?;
    let text = parse_chat_reply(&reply)?
        .ok_or_else(|| PyErr::new("ValueError", "vision reply carried no message content"))?;
    Ok((text, reply))
}

/// `{"prompt": usage.get("prompt_tokens"), "completion": ...}` from `reply.get("usage") or {}`.
pub fn tokens(reply: &Value) -> Py<Value> {
    let usage = py::or_dict(py::get(reply, "usage")?);
    Ok(py::dict(vec![
        (
            "prompt",
            py::get(&usage, "prompt_tokens")?
                .cloned()
                .unwrap_or(Value::Null),
        ),
        (
            "completion",
            py::get(&usage, "completion_tokens")?
                .cloned()
                .unwrap_or(Value::Null),
        ),
    ]))
}

/// `reply.get("model") or model`.
pub fn reply_model(reply: &Value, model: &str) -> Value {
    reply
        .get("model")
        .filter(|m| m.truthy())
        .cloned()
        .unwrap_or_else(|| s(model))
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

/// Structured progress stage callback for `describe --progress`.
pub type ProgressFn<'a> = &'a dyn Fn(&Value);

/// Emit one sorted-key JSONL progress event to stderr without touching stdout.
pub fn stderr_progress_emitter(event: &Value) {
    let mut err = std::io::stderr().lock();
    best_effort::said(err.write_all(pyjson::dumps(event, None).as_bytes()));
    best_effort::said(err.write_all(b"\n"));
    best_effort::said(err.flush());
}

fn row_number(row: &Value) -> Option<i64> {
    match field(row, "number") {
        Value::Int(digits) => digits.parse::<i64>().ok(),
        _ => None,
    }
}

fn emit_progress(
    progress: Option<ProgressFn<'_>>,
    phase: &str,
    place: &Value,
    number: Option<i64>,
    snapshot_ms: Option<i64>,
) {
    let Some(cb) = progress else {
        return;
    };
    let place_str = place.truthy().then(|| vstr(place));
    let stage = crate::text::describe_progress_stage(phase, place_str.as_deref(), number);
    let mut pairs: Vec<(&'static str, Value)> = Vec::with_capacity(5);
    pairs.push(("phase", s(phase)));
    if place_str.is_some() {
        pairs.push(("place", place.clone()));
    }
    if let Some(ms) = snapshot_ms {
        pairs.push(("snapshot_ms", int(ms)));
    }
    pairs.push(("stage", s(&stage)));
    pairs.push(("type", s("progress")));
    let event = py::dict(pairs);
    cb(&event);
}

/// `look`'s keyword arguments: `save`, `event_id`, `ring_dir`, `fresh_within_s` and `progress`.
#[derive(Clone, Copy)]
pub struct LookOpts<'a> {
    pub save: Option<&'a str>,
    pub event_id: Option<&'a str>,
    pub ring_dir: &'a str,
    pub fresh_within: Option<(i64, &'a str)>,
    pub progress: Option<ProgressFn<'a>>,
}

fn save_snapshot_safe(path: &str, jpeg: &[u8]) -> Py<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| file_err(&e, path))?;
    if !file
        .metadata()
        .map_err(|e| file_err(&e, path))?
        .file_type()
        .is_file()
    {
        return Err(file_err(
            &std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
            path,
        ));
    }
    file.set_len(0).map_err(|e| file_err(&e, path))?;
    file.write_all(jpeg).map_err(|e| file_err(&e, path))
}

/// `look(row, ...)`: (receipt, exit code).
pub fn look(ctx: &mut Ctx, row: &Value, env: &Env, ask: &Ask, opts: LookOpts) -> Py<(Value, i32)> {
    let LookOpts {
        save,
        event_id,
        ring_dir,
        fresh_within,
        progress,
    } = opts;
    if field(row, "source") == s("ring") {
        return look_ring(ctx, row, env, ask, ring_dir, fresh_within, progress);
    }
    let camera = vstr(&field(row, "camera"));
    let place = place_of(row);
    let number = row_number(row);
    let which = if place.truthy() {
        format!("the {} camera", vstr(&place))
    } else {
        format!("camera {camera}")
    };
    let started = ctx.clock.monotonic();
    emit_progress(progress, "snapshot", &place, number, None);
    let frigate_url = env
        .get_or("FRIGATE_URL", crate::DEFAULT_FRIGATE_URL)
        .to_string();
    let mut frigate = Frigate::new(
        &frigate_url,
        env.get("FRIGATE_USER"),
        env.get("FRIGATE_PASSWORD"),
        ask.timeout,
    );
    let event = crate::opt(event_id);
    let fetched: Py<Result<Vec<u8>, Value>> = (|| {
        frigate.login()?;
        if let Some(id) = event_id.filter(|e| !e.is_empty()) {
            let jpeg = frigate.event_snapshot(id, ask.height)?;
            if jpeg.len() > crate::EVENT_FRAME_MAX_BYTES {
                return Ok(Ok(frigate.event_thumbnail(id)?));
            }
            return Ok(Ok(jpeg));
        }
        let fps = match frigate.camera_fps(&camera) {
            Ok(fps) => fps,
            Err(e) if caught(&e) => None,
            Err(e) => return Err(e),
        };
        if let Some(fps) = fps.filter(|f| *f < crate::STALLED_BELOW_FPS) {
            return Ok(Err(py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("camera_stalled")),
                ("camera", s(&camera)),
                ("place", place.clone()),
                ("subject", field(row, "subject")),
                ("event_id", event.clone()),
                ("hop", s("camera")),
                ("host", Value::Null),
                ("reason", s("no_frames")),
                ("fps", Value::Float(fps)),
                (
                    "words",
                    s(&format!(
                        "{} is not sending frames to Frigate ({} fps), so there is no live view.",
                        upper_first(&which),
                        fmt_g(fps)
                    )),
                ),
            ])));
        }
        Ok(Ok(frigate.snapshot(&camera, ask.height)?))
    })();
    let jpeg = match fetched {
        Ok(Ok(jpeg)) => jpeg,
        Ok(Err(stalled)) => return Ok((stalled, 2)),
        Err(e) if caught(&e) => {
            let hop = hop_failure("frigate", &frigate_url, &e)?;
            let words = format!("No frame from {which}: {}.", vstr(&hop[3].1));
            let mut items = vec![
                ("ok", Value::Bool(false)),
                ("error", s("snapshot_failed")),
                ("camera", s(&camera)),
                ("place", place.clone()),
                ("subject", field(row, "subject")),
                ("event_id", event),
                ("message", s(&cut(&e.msg, 300))),
            ];
            items.extend(hop);
            let mut receipt = py::dict(items);
            py::set(&mut receipt, "words", s(&words));
            return Ok((receipt, 2));
        }
        Err(e) => return Err(e),
    };
    let snapshot_ms = ctx.ms_since(started);
    if let Some(path) = save {
        save_snapshot_safe(path, &jpeg)?;
    }
    emit_progress(progress, "describe", &place, number, Some(snapshot_ms));
    let model = env.get_or("VISION_MODEL", "default").to_string();
    let vision_url = env
        .get_or("VISION_URL", crate::DEFAULT_VISION_URL)
        .to_string();
    let describe_started = ctx.clock.monotonic();
    let (raw, reply) = match describe_frame(env, ask, &place, &jpeg, None) {
        Ok(v) => v,
        Err(e) if caught(&e) => {
            let hop = hop_failure("vision_model", &vision_url, &e)?;
            let words = format!(
                "{}'s frame came back, but {}. The camera itself is fine.",
                upper_first(&which),
                vstr(&hop[3].1)
            );
            let mut items = vec![
                ("ok", Value::Bool(false)),
                ("error", s("vision_failed")),
                ("camera", s(&camera)),
                ("place", place.clone()),
                ("subject", field(row, "subject")),
                ("event_id", event),
                ("snapshot_bytes", int(jpeg.len() as i64)),
                ("ms", py::dict(vec![("snapshot", int(snapshot_ms))])),
                ("message", s(&cut(&e.msg, 300))),
            ];
            items.extend(hop);
            let mut receipt = py::dict(items);
            py::set(&mut receipt, "words", s(&words));
            return Ok((receipt, 3));
        }
        Err(e) => return Err(e),
    };
    let describe_ms = ctx.ms_since(describe_started);
    let tokens = tokens(&reply)?;
    Ok((
        py::dict(vec![
            ("ok", Value::Bool(true)),
            ("camera", s(&camera)),
            ("place", place),
            ("subject", field(row, "subject")),
            ("event_id", event),
            ("question", s(ask.question)),
            ("text", Value::Str(spoken_sentence(&raw))),
            ("raw_chars", int(raw.len() as i64)),
            ("model", reply_model(&reply, &model)),
            ("snapshot_bytes", int(jpeg.len() as i64)),
            ("tokens", tokens),
            (
                "ms",
                py::dict(vec![
                    ("snapshot", int(snapshot_ms)),
                    ("describe", int(describe_ms)),
                    ("total", int(ctx.ms_since(started))),
                ]),
            ),
        ]),
        0,
    ))
}

/// `look_ring(row, ...)`: a Ring device's latest motion or doorbell frame, never live.
pub fn look_ring(
    ctx: &mut Ctx,
    row: &Value,
    env: &Env,
    ask: &Ask,
    ring_dir: &str,
    fresh_within: Option<(i64, &str)>,
    progress: Option<ProgressFn<'_>>,
) -> Py<(Value, i32)> {
    let subject_value = field(row, "subject");
    let subject = if subject_value.truthy() {
        vstr(&subject_value)
    } else {
        String::new()
    };
    let place = place_of(row);
    let number = row_number(row);
    let started = ctx.clock.monotonic();
    emit_progress(progress, "snapshot", &place, number, None);
    let frames_dir = crate::expanduser(ring_dir);
    let mut found = ring_frame(&frames_dir, &subject, ctx.clock.time());
    if let (Some(_), Some((fresh, fresh_text))) = (&found, fresh_within) {
        let mut waited = 0.0;
        while found.as_ref().is_some_and(|f| f.age > fresh) && waited < 12.0 {
            ctx.clock.sleep(1.0);
            waited += 1.0;
            found = ring_frame(&frames_dir, &subject, ctx.clock.time());
        }
        if let Some(frame) = found.as_ref().filter(|f| f.age > fresh) {
            return Ok((
                py::dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s("no_fresh_frame")),
                    ("camera", s(&subject)),
                    ("place", place),
                    ("subject", s(&subject)),
                    ("live", Value::Bool(false)),
                    ("frame", frame.facts()),
                    (
                        "message",
                        s(&format!("the cached snapshot is older than {fresh_text} s")),
                    ),
                ]),
                2,
            ));
        }
    }
    let Some(frame) = found else {
        return Ok((
            py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("no_event_frame")),
                ("camera", s(&subject)),
                ("place", place),
                ("subject", s(&subject)),
                ("live", Value::Bool(false)),
                (
                    "message",
                    s("no motion or doorbell snapshot from this Ring device is cached yet"),
                ),
            ]),
            2,
        ));
    };
    let facts = frame.facts();
    let when = vstr(&field(&facts, "when"));
    let place_text = if place.truthy() {
        format!("the {} camera", vstr(&place))
    } else {
        "this camera".to_string()
    };
    let happened = frame.happened();
    let note = format!(
        "This is {place_text}'s snapshot from its last {happened}, {when}, not a live view."
    );
    emit_progress(
        progress,
        "describe",
        &place,
        number,
        Some(ctx.ms_since(started)),
    );
    let model = env.get_or("VISION_MODEL", "default").to_string();
    let (raw, reply) = match describe_frame(env, ask, &place, &frame.jpeg, Some(&note)) {
        Ok(v) => v,
        Err(e) if caught(&e) => {
            return Ok((
                py::dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s("vision_failed")),
                    ("camera", s(&subject)),
                    ("place", place),
                    ("subject", s(&subject)),
                    ("live", Value::Bool(false)),
                    ("frame", facts),
                    ("snapshot_bytes", int(frame.jpeg.len() as i64)),
                    ("message", s(&cut(&e.msg, 300))),
                ]),
                3,
            ))
        }
        Err(e) => return Err(e),
    };
    let tokens = tokens(&reply)?;
    Ok((
        py::dict(vec![
            ("ok", Value::Bool(true)),
            ("camera", s(&subject)),
            ("place", place),
            ("subject", s(&subject)),
            ("question", s(ask.question)),
            ("text", Value::Str(spoken_sentence(&raw))),
            ("raw_chars", int(raw.len() as i64)),
            ("live", Value::Bool(false)),
            ("frame", facts),
            (
                "note",
                s(&format!(
                    "From {place_text}'s last {happened} snapshot, {when} \u{2014} not a live view."
                )),
            ),
            ("model", reply_model(&reply, &model)),
            ("snapshot_bytes", int(frame.jpeg.len() as i64)),
            ("tokens", tokens),
            ("ms", py::dict(vec![("total", int(ctx.ms_since(started)))])),
        ]),
        0,
    ))
}

/// `camera_words(row)`: "camera 3", or the subject when the camera has no number.
fn camera_words(row: &Value) -> String {
    let number = field(row, "number");
    if number.truthy() {
        return format!("camera {}", vstr(&number));
    }
    let subject = field(row, "subject");
    vstr(&if subject.truthy() {
        subject
    } else {
        field(row, "camera")
    })
}

/// `place_words(place_of(row))` for `same_place` (a non-string place is the AttributeError on `.strip`).
fn row_place_words(row: &Value) -> Py<String> {
    match place_of(row) {
        Value::Null => Ok(String::new()),
        Value::Str(text) => Ok(place_words(&pyjson::lossy(&text))),
        other if !other.truthy() => Ok(String::new()),
        other => Err(py::attr_error(&other, "strip")),
    }
}

fn setdefault(receipt: &mut Value, key: &str, value: Value) {
    if receipt.get(key).is_none() {
        py::set(receipt, key, value);
    }
}

/// `look_place(rows, row, asked, ...)`: `look`, and past a stalled camera at a named place, the next live one.
pub fn look_place(
    ctx: &mut Ctx,
    rows: &[Value],
    picked: &crate::camera::Picked,
    asked: Option<&str>,
    env: &Env,
    ask: &Ask,
    opts: LookOpts,
) -> Py<(Value, i32)> {
    let row = &picked.row;
    let (mut receipt, code) = look(ctx, row, env, ask, opts)?;
    setdefault(&mut receipt, "number", field(row, "number"));
    if field(&receipt, "error") != s("camera_stalled") {
        return Ok((receipt, code));
    }
    let mut others = Vec::new();
    for (k, other) in rows.iter().enumerate() {
        if Some(k) == picked.index || field(other, "source") != s("frigate") {
            continue;
        }
        let (here, there) = (row_place_words(other)?, row_place_words(row)?);
        if !here.is_empty() && here == there {
            others.push(other);
        }
    }
    if others.is_empty() {
        return Ok((receipt, code));
    }
    let named = py::lower(&py::strip(asked.unwrap_or("")));
    let lowered = |v: Value| {
        if v.truthy() {
            py::lower(&vstr(&v))
        } else {
            String::new()
        }
    };
    if camera_number(asked)?.is_some()
        || named == py::lower(&vstr(&field(row, "camera")))
        || named == lowered(field(row, "subject"))
    {
        let also: Vec<Value> = others
            .iter()
            .map(|o| {
                py::dict(vec![
                    ("camera", field(o, "camera")),
                    ("subject", field(o, "subject")),
                    ("number", field(o, "number")),
                ])
            })
            .collect();
        py::set(&mut receipt, "also_here", Value::List(also));
        return Ok((receipt, code));
    }
    let stall_row = |stalled: &Value, refusal: &Value| {
        py::dict(vec![
            ("camera", field(stalled, "camera")),
            ("subject", field(stalled, "subject")),
            ("number", field(stalled, "number")),
            ("fps", field(refusal, "fps")),
        ])
    };
    let mut skipped = vec![stall_row(row, &receipt)];
    for other in others {
        let (mut answer, answer_code) = look(ctx, other, env, ask, opts)?;
        if field(&answer, "error") == s("camera_stalled") {
            skipped.push(stall_row(other, &answer));
            continue;
        }
        setdefault(&mut answer, "number", field(other, "number"));
        py::set(&mut answer, "stalled_skipped", Value::List(skipped));
        let place = place_of(row);
        let place = if place.truthy() {
            vstr(&place)
        } else {
            "there".to_string()
        };
        let note = format!(
            "{} in the {place} is not sending frames, so this is from {}.",
            capitalize(&camera_words(row)),
            camera_words(other)
        );
        py::set(&mut answer, "note", s(&note));
        return Ok((answer, answer_code));
    }
    py::set(
        &mut receipt,
        "stalled_skipped",
        Value::List(skipped[1..].to_vec()),
    );
    Ok((receipt, code))
}

/// `sweep(rows, ...)`: every mapped Frigate camera in turn, bounded by `budget_ms` when it is over 0.
pub fn sweep(
    ctx: &mut Ctx,
    rows: &[Value],
    env: &Env,
    ask: &Ask,
    budget: (i64, &str),
    ring_dir: &str,
    progress: Option<ProgressFn<'_>>,
) -> Py<Value> {
    let (budget_ms, budget_text) = budget;
    let started = ctx.clock.monotonic();
    let mut looks = Vec::new();
    let mut skipped = 0i64;
    for row in rows {
        if !field(row, "camera").truthy() || field(row, "source") == s("ring") {
            continue;
        }
        let elapsed = ctx.ms_since(started);
        if budget_ms > 0 && elapsed >= budget_ms {
            skipped += 1;
            looks.push(py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("budget_exhausted")),
                ("camera", field(row, "camera")),
                ("subject", field(row, "subject")),
                ("place", place_of(row)),
            ]));
            continue;
        }
        let opts = LookOpts {
            save: None,
            event_id: None,
            ring_dir,
            fresh_within: None,
            progress,
        };
        let (receipt, _) = look(ctx, row, env, ask, opts)?;
        looks.push(receipt);
    }
    let answered = looks.iter().filter(|r| field(r, "ok").truthy()).count() as i64;
    Ok(py::dict(vec![
        ("ok", Value::Bool(answered > 0)),
        (
            "error",
            if answered > 0 {
                Value::Null
            } else {
                s("no_camera_answered")
            },
        ),
        ("question", s(ask.question)),
        ("cameras", int(looks.len() as i64)),
        ("answered", int(answered)),
        ("skipped", int(skipped)),
        (
            "budget_ms",
            if budget_ms != 0 {
                Value::Int(budget_text.to_string())
            } else {
                Value::Null
            },
        ),
        ("looks", Value::List(looks)),
        ("ms", py::dict(vec![("total", int(ctx.ms_since(started)))])),
    ]))
}

/// `str_of` for a static receipt text (keeps the imports honest for the unit tests).
pub fn text(value: &str) -> Value {
    Value::Str(str_of(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_read_like_the_python() {
        let reply = |v: &str| pyjson::loads(&str_of(v)).unwrap();
        let got =
            parse_chat_reply(&reply(r#"{"choices": [{"message": {"content": "Hi."}}]}"#)).unwrap();
        assert_eq!(got, Some(str_of("Hi.")));
        assert_eq!(
            parse_chat_reply(&reply(r#"{"choices": []}"#)).unwrap(),
            None
        );
        let err = parse_chat_reply(&reply("[1]")).unwrap_err();
        assert_eq!(
            err.last_line(),
            "AttributeError: 'list' object has no attribute 'get'"
        );
        let err = parse_chat_reply(&reply(r#"{"choices": {"a": 1}}"#)).unwrap_err();
        assert_eq!(err.last_line(), "KeyError: 0");
        let parts =
            reply(r#"{"choices": [{"message": {"content": [{"text": "a"}, 1, {"text": "b"}]}}]}"#);
        assert_eq!(parse_chat_reply(&parts).unwrap(), Some(str_of("a b")));
        assert_eq!(text("x"), s("x"));
    }

    #[test]
    fn save_snapshot_safe_rejects_symlinks_and_fifos() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "vulpine-vision-save-hardening-{}",
            std::process::id()
        ));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let target = dir.join("victim.jpg");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.join("link.jpg");
        symlink(&target, &link).unwrap();
        assert!(save_snapshot_safe(&link.to_string_lossy(), b"overwrite").is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");

        let fifo = dir.join("pipe.jpg");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: mkfifo with valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(save_snapshot_safe(&fifo.to_string_lossy(), b"data").is_err());

        let out = dir.join("frame.jpg");
        save_snapshot_safe(&out.to_string_lossy(), b"\xff\xd8\xff").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"\xff\xd8\xff");

        best_effort::remove_dir_all(&dir);
    }
}
