//! `change`: a camera's previous and current finished-event snapshots in ONE two-image chat request,
//! earlier first, answered as `{answer, changed, reason, summary, confidence, confidence_source}`. `answer` is
//! `changed`, `unchanged` or `overlay_only` (only the printed time or the detector's marks differ).

use vulpine_home::net::PyErr;
use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::camera::{place_of, Env};
use crate::frames::portable;
use crate::hops::{self, Frigate};
use crate::image::{self, data_url, image_mime, pixel_height};
use crate::look::{first, parse_chat_reply, reply_model, tokens};
use crate::text::{change_words, says_no_change, says_overlay_only, spoken_sentence, HEDGES};
use crate::{caught, cut, field, s, vstr, Ctx, Py};

const CHANGE_STATE: &str = concat!(
    "Two still frames from the same fixed home security camera, the earlier one first. ",
    "Boxes and labels drawn on a frame are the detector's marks, not part of the scene."
);
const CHANGE_INSTRUCTIONS: &str =
    "Same scene: what is different in the second image? Answer in one sentence. Say 'nothing' if nothing is different.";
const THIRD_ANSWER: &str =
    "Say 'only the marks' if only the printed time or the detector's boxes differ.";
const CHANGE_SYSTEM_PROMPT: &str = concat!(
    "You compare two still frames from one home security camera for a voice assistant. ",
    "Answer in ONE short spoken sentence, plain words, no lists, no markdown. ",
    "Never guess a person's name or identity."
);

/// What `change` was asked.
pub struct ChangeAsk<'a> {
    pub events: Option<&'a [String]>,
    pub timeout: f64,
    pub height: &'a str,
    pub max_tokens: &'a str,
    pub mask: bool,
    pub clean: bool,
    pub third_answer: bool,
}

/// `build_change_request(...)`.
fn build_change_request(
    model: &str,
    previous: &[u8],
    current: &[u8],
    place: &Value,
    ask: &ChangeAsk,
) -> Py<Value> {
    let where_ = if place.truthy() {
        format!(" ({} camera)", vstr(place))
    } else {
        String::new()
    };
    let mut text = format!("{CHANGE_STATE}{where_} {CHANGE_INSTRUCTIONS}");
    if ask.third_answer {
        text.push(' ');
        text.push_str(THIRD_ANSWER);
    }
    let image = |data: &[u8]| -> Py<Value> {
        Ok(py::dict(vec![
            ("type", s("image_url")),
            ("image_url", py::dict(vec![("url", s(&data_url(data)?))])),
        ]))
    };
    Ok(py::dict(vec![
        ("model", s(model)),
        ("max_tokens", Value::Int(ask.max_tokens.to_string())),
        ("temperature", Value::Float(0.1)),
        (
            "messages",
            Value::List(vec![
                py::dict(vec![
                    ("role", s("system")),
                    ("content", s(CHANGE_SYSTEM_PROMPT)),
                ]),
                py::dict(vec![
                    ("role", s("user")),
                    (
                        "content",
                        Value::List(vec![
                            py::dict(vec![("type", s("text")), ("text", s(&text))]),
                            image(previous)?,
                            image(current)?,
                        ]),
                    ),
                ]),
            ]),
        ),
    ]))
}

/// `first_token_probability(reply)`: exp(logprob) of the first token, rounded to 4, or `None`.
fn first_token_probability(reply: &Value) -> Py<Option<f64>> {
    let Some(choices) = py::get(reply, "choices")?.filter(|c| c.truthy()) else {
        return Ok(None);
    };
    let choice = first(choices)?;
    let logprobs = py::or_dict(py::get(&choice, "logprobs")?);
    let Some(content) = py::get(&logprobs, "content")?.filter(|c| c.truthy()) else {
        return Ok(None);
    };
    let head = first(content)?;
    if !matches!(head, Value::Dict(_)) {
        return Ok(None);
    }
    let exp_finite = |x: f64| {
        let p = x.exp();
        p.is_finite().then(|| py::py_round_n(p, 4))
    };
    Ok(match head.get("logprob") {
        Some(Value::Int(digits)) => exp_finite(digits.parse::<f64>().unwrap_or(0.0)),
        Some(Value::Float(x)) => exp_finite(*x),
        _ => None,
    })
}

/// `parse_change(raw, reply)`: the typed answer's six keys, in order.
fn parse_change(raw: &[u32], reply: &Value) -> Py<Vec<(&'static str, Value)>> {
    let mut summary = spoken_sentence(raw);
    let words = change_words(&summary);
    let answer = if words.is_empty() {
        "changed"
    } else if says_no_change(&words) {
        "unchanged"
    } else if says_overlay_only(&words) {
        "overlay_only"
    } else {
        "changed"
    };
    let changed = !words.is_empty() && answer == "changed";
    let (confidence, source) = match first_token_probability(reply)? {
        Some(p) => (p, "logprobs"),
        None if words.is_empty() => (0.0, "lexical"),
        None => {
            let padded = format!("{words} ");
            let hedged = HEDGES.iter().any(|h| padded.contains(h));
            (if hedged { 0.6 } else { 0.9 }, "lexical")
        }
    };
    if !changed && !words.is_empty() {
        summary = str_of("Nothing has changed.");
    }
    Ok(vec![
        ("answer", s(answer)),
        ("changed", Value::Bool(changed)),
        (
            "reason",
            if answer == "overlay_only" {
                s("overlay_only")
            } else {
                Value::Null
            },
        ),
        ("summary", Value::Str(summary)),
        ("confidence", Value::Float(confidence)),
        ("confidence_source", s(source)),
    ])
}

/// `recent_events(frigate, camera)`: the camera's two newest finished events with a snapshot.
fn recent_events(frigate: &mut Frigate, camera: &str) -> Py<Vec<Value>> {
    let camera = hops::safe_url_segment(camera)?;
    let query = format!("cameras={camera}&limit=2&has_snapshot=1&in_progress=0");
    let rows = py::loads_bytes(&frigate.get(&format!("/api/events?{query}"))?)?;
    let Value::List(rows) = rows else {
        return Err(PyErr::new("ValueError", "the events list is not a list"));
    };
    Ok(rows
        .into_iter()
        .filter(|row| {
            matches!(row, Value::Dict(_)) && {
                let id = field(row, "id");
                portable(&if id.truthy() {
                    vstr(&id)
                } else {
                    String::new()
                })
            }
        })
        .collect())
}

fn event_fact(row: &Value) -> Value {
    py::dict(vec![
        ("id", field(row, "id")),
        ("label", field(row, "label")),
        ("start_time", field(row, "start_time")),
        ("end_time", field(row, "end_time")),
    ])
}

/// `clean_frame(frigate, event_id, height, timeout)`: the clean copy as a JPEG and its fetched height.
fn clean_frame(
    frigate: &mut Frigate,
    event_id: &str,
    height: &str,
    timeout: f64,
) -> Py<Option<(Vec<u8>, Option<i64>)>> {
    let data = match frigate.event_snapshot_clean(event_id) {
        Ok(d) => d,
        Err(e) if caught(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    if data.is_empty() {
        return Ok(None);
    }
    let tall = pixel_height(&data);
    let wanted = crate::lit_i64(height);
    let shrink = tall.is_none_or(|t| t > wanted);
    let jpeg = image::to_jpeg(&data, shrink.then_some(height), timeout);
    match jpeg {
        Some(j) if !j.is_empty() && image_mime(&j) == Some("image/jpeg") => Ok(Some((j, tall))),
        _ => Ok(None),
    }
}

fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

fn opt_int(n: Option<i64>) -> Value {
    n.map_or(Value::Null, int)
}

/// `change(row, env, ...)`: (receipt, exit code).
pub fn change(ctx: &mut Ctx, row: &Value, env: &Env, ask: &ChangeAsk) -> Py<(Value, i32)> {
    let camera = vstr(&field(row, "camera"));
    let place = place_of(row);
    let started = ctx.clock.monotonic();
    let mut receipt = py::dict(vec![
        ("ok", Value::Bool(false)),
        ("error", Value::Null),
        ("camera", s(&camera)),
        ("place", place.clone()),
        ("subject", field(row, "subject")),
        ("events", Value::Null),
        ("ms", Value::Dict(Vec::new())),
    ]);
    let mut ms: Vec<(&'static str, i64)> = Vec::new();
    let fail = |ctx: &Ctx,
                receipt: &mut Value,
                ms: &mut Vec<(&'static str, i64)>,
                error: &str,
                code: i32,
                message: &str| {
        py::set(receipt, "error", s(error));
        py::set(receipt, "message", s(&cut(message, 300)));
        ms.push(("total", ctx.ms_since(started)));
        let shown: Vec<(&str, Value)> = ms.iter().map(|(k, v)| (*k, int(*v))).collect();
        py::set(receipt, "ms", py::dict(shown));
        Ok((receipt.clone(), code))
    };
    if let Some(events) = ask.events {
        if events.len() != 2 || !events.iter().all(|e| portable(e)) {
            return fail(
                ctx,
                &mut receipt,
                &mut ms,
                "bad_event_id",
                1,
                "--events takes two portable event ids, previous then current",
            );
        }
    }
    let mut frigate = Frigate::new(
        env.get_or("FRIGATE_URL", crate::DEFAULT_FRIGATE_URL),
        env.get("FRIGATE_USER"),
        env.get("FRIGATE_PASSWORD"),
        ask.timeout,
    );
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut sizes: Vec<Value> = Vec::new();
    let fetched: Py<Result<(), (String, i32, String)>> = (|| {
        frigate.login()?;
        let ids: Vec<String> = match ask.events {
            None => {
                let rows = recent_events(&mut frigate, &camera)?;
                if rows.len() < 2 {
                    return Ok(Err((
                        "not_enough_events".to_string(),
                        2,
                        format!("{} finished event(s) with a snapshot", rows.len()),
                    )));
                }
                let (current, previous) = (&rows[0], &rows[1]);
                py::set(
                    &mut receipt,
                    "events",
                    py::dict(vec![
                        ("previous", event_fact(previous)),
                        ("current", event_fact(current)),
                    ]),
                );
                vec![vstr(&field(previous, "id")), vstr(&field(current, "id"))]
            }
            Some(events) => {
                py::set(
                    &mut receipt,
                    "events",
                    py::dict(vec![
                        ("previous", py::dict(vec![("id", s(&events[0]))])),
                        ("current", py::dict(vec![("id", s(&events[1]))])),
                    ]),
                );
                events.to_vec()
            }
        };
        ms.push(("events", ctx.ms_since(started)));
        for event_id in &ids {
            let clean = if ask.clean {
                clean_frame(&mut frigate, event_id, ask.height, ask.timeout)?
            } else {
                None
            };
            let (mut data, fetched_bytes, tall, mut how) = match clean {
                Some((data, tall)) => (data, None, tall, "clean"),
                None => {
                    let data = frigate.event_snapshot(event_id, ask.height)?;
                    let size = data.len() as i64;
                    let tall = pixel_height(&data);
                    (data, Some(size), tall, "snapshot")
                }
            };
            let too_big = match tall {
                Some(t) => t > crate::lit_i64(ask.height),
                None => fetched_bytes.unwrap_or(0) > crate::EVENT_FRAME_MAX_BYTES as i64,
            };
            if how != "clean" && too_big {
                match image::downscale(&data, ask.height, ask.timeout) {
                    Some(small) if !small.is_empty() => {
                        data = small;
                        how = "snapshot_sips";
                    }
                    _ => {
                        data = frigate.event_thumbnail(event_id)?;
                        how = "thumbnail";
                    }
                }
            }
            if image_mime(&data).is_none() {
                return Err(PyErr::new(
                    "ValueError",
                    format!("event {event_id}'s snapshot is neither a PNG nor a JPEG"),
                ));
            }
            let mut masked = Value::Null;
            if ask.mask {
                let painted = image::mask_overlay(&data, ask.timeout);
                masked = Value::Bool(painted.is_some());
                if let Some(p) = painted {
                    data = p;
                }
            }
            sizes.push(py::dict(vec![
                ("bytes", int(data.len() as i64)),
                ("fetched_bytes", opt_int(fetched_bytes)),
                ("fetched_height", opt_int(tall)),
                ("from", s(how)),
                ("mime", image_mime(&data).map_or(Value::Null, s)),
                ("masked", masked),
            ]));
            frames.push(data);
        }
        Ok(Ok(()))
    })();
    match fetched {
        Ok(Ok(())) => {}
        Ok(Err((error, code, message))) => {
            return fail(ctx, &mut receipt, &mut ms, &error, code, &message)
        }
        Err(e) if caught(&e) => {
            let message = e.msg.clone();
            return fail(ctx, &mut receipt, &mut ms, "snapshot_failed", 2, &message);
        }
        Err(e) => return Err(e),
    }
    py::set(&mut receipt, "images", Value::List(sizes));
    let events_ms = ms
        .iter()
        .find(|(k, _)| *k == "events")
        .map_or(0, |(_, v)| *v);
    ms.push(("snapshots", ctx.ms_since(started) - events_ms));
    let model = env.get_or("VISION_MODEL", "default").to_string();
    let body = build_change_request(&model, &frames[0], &frames[1], &place, ask)?;
    let asked = ctx.clock.monotonic();
    let url = env.get_or("VISION_URL", crate::DEFAULT_VISION_URL);
    let answered: Py<(Vec<u32>, Value)> = (|| {
        let reply = hops::chat(url, &body, env.get("VISION_API_KEY"), ask.timeout * 6.0)?;
        let raw = parse_chat_reply(&reply)?
            .ok_or_else(|| PyErr::new("ValueError", "vision reply carried no message content"))?;
        Ok((raw, reply))
    })();
    let (raw, reply) = match answered {
        Ok(v) => v,
        Err(e) if caught(&e) => {
            ms.push(("compare", ctx.ms_since(asked)));
            let message = e.msg.clone();
            return fail(ctx, &mut receipt, &mut ms, "vision_failed", 3, &message);
        }
        Err(e) => return Err(e),
    };
    ms.push(("compare", ctx.ms_since(asked)));
    let tokens = tokens(&reply)?;
    for (key, value) in parse_change(&raw, &reply)? {
        py::set(&mut receipt, key, value);
    }
    py::set(&mut receipt, "ok", Value::Bool(true));
    py::set(&mut receipt, "raw_chars", int(raw.len() as i64));
    py::set(&mut receipt, "model", reply_model(&reply, &model));
    py::set(&mut receipt, "tokens", tokens);
    ms.push(("total", ctx.ms_since(started)));
    let shown: Vec<(&str, Value)> = ms.iter().map(|(k, v)| (*k, int(*v))).collect();
    py::set(&mut receipt, "ms", py::dict(shown));
    Ok((receipt, 0))
}

/// The unknown-camera refusal's `cameras`: every non-Ring row.
pub fn frigate_rows(rows: &[Value]) -> Value {
    Value::List(
        rows.iter()
            .filter(|r| field(r, "source") != s("ring"))
            .cloned()
            .collect(),
    )
}

/// `pyjson` stays used for the tests' decoding.
pub fn decode(text: &str) -> Value {
    pyjson::loads(&str_of(text)).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typed_answer_reads_the_sentence() {
        let get = |raw: &str, reply: &str| {
            let out = parse_change(&str_of(raw), &decode(reply)).unwrap();
            (vstr(&out[0].1), out[4].1.clone(), vstr(&out[3].1))
        };
        assert_eq!(get("A dog is now on the lawn.", "{}").0, "changed");
        assert_eq!(
            get("Nothing.", "{}"),
            (
                "unchanged".into(),
                Value::Float(0.9),
                "Nothing has changed.".into()
            )
        );
        assert_eq!(get("Maybe a cat.", "{}").1, Value::Float(0.6));
        assert_eq!(get("", "{}").1, Value::Float(0.0));
        let logprobs = r#"{"choices": [{"logprobs": {"content": [{"logprob": -0.105}]}}]}"#;
        assert_eq!(get("Nothing.", logprobs).1, Value::Float(0.9003));
    }
}
