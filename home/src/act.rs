//! Contract 3, verbs on subjects: `act` (one subject or a room / zone group), `act_one`
//! with its policy (allow kinds, confirm subjects, the confirm code, the hazard denylist, the light feature gate,
//! `play_station`), the measured ack, `undo_plan` and `restore`, as the Python original does them, receipt key for key.

use crate::ha::Rest;
use crate::home::{self, kind_of, kind_verbs, subject_spec, subject_verbs};
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, int, is_number, or_dict, s, set, text};
use crate::pyjson::{self, lossy, Value};
use crate::radio;
use crate::resolve::{resolve_subject_full, resolver_of};
use crate::Ctx;

const LOCK_SETTLE_S: f64 = 12.0;
const LOCK_TRANSIT: [&str; 3] = ["locking", "unlocking", "opening"];

/// The gateway's policy and the caller's context for one call.
#[derive(Clone)]
pub struct Policy {
    pub allow_kinds: Vec<String>,
    pub confirm_subjects: Vec<String>,
    pub settle_s: f64,
    pub owner: Option<String>,
}

/// The shared REST client of a group, or the per-call one.
pub(crate) enum Upstream<'a> {
    Shared(&'a Rest),
    PerCall,
}

#[path = "act_ceiling.rs"]
pub mod ceiling; // A room speaker's max_volume, from the rooms file
#[path = "act_expected.rs"]
mod expected;
#[path = "act_unavailable.rs"]
mod unavailable;
use expected::{expected_met, expected_repr, Expected};

/// `int(round(x))` with Python's errors for NaN and infinity.
fn round_int(x: f64) -> Result<i64, PyErr> {
    if x.is_nan() {
        return Err(py::value_error("cannot convert float NaN to integer"));
    }
    if x.is_infinite() {
        return Err(PyErr::new(
            "OverflowError",
            "cannot convert float infinity to integer",
        ));
    }
    Ok(py::py_round(x))
}

/// `summarize_state(kind, raw)`: the part of an upstream state a receipt shows.
pub fn summarize_state(kind: &str, raw: Option<&Value>) -> Result<Value, PyErr> {
    let raw = match raw {
        Some(r) if r.truthy() => r,
        _ => return Ok(dict(vec![("state", s("unknown"))])),
    };
    let attrs = or_dict(get(raw, "attributes")?);
    let state = text(&getv(raw, "state")?);
    match kind {
        "media_player" => {
            let mut out = dict(vec![("state", s(home::media_state(Some(&state))))]);
            if let Some(v) = get(&attrs, "volume_level")? {
                if is_number(Some(v)) {
                    set(&mut out, "volume", int(round_int(py::as_f64(v) * 100.0)?));
                }
            }
            if let Some(m) = get(&attrs, "is_volume_muted")? {
                if *m != Value::Null {
                    set(&mut out, "muted", Value::Bool(m.truthy()));
                }
            }
            Ok(out)
        }
        "light" => {
            let mut out = dict(vec![("state", s(&state))]);
            if let Some(b) = get(&attrs, "brightness")? {
                if is_number(Some(b)) {
                    set(
                        &mut out,
                        "brightness",
                        int(round_int(py::as_f64(b) / 255.0 * 100.0)?),
                    );
                }
            }
            Ok(out)
        }
        "lock" => {
            let mut out = dict(vec![("state", s(&state))]);
            if let Some(b) = get(&attrs, "battery_level")? {
                if is_number(Some(b)) {
                    set(&mut out, "battery", int(home::int_of_number(b)?));
                }
            }
            Ok(out)
        }
        "climate" => climate::summary(raw),
        _ => Ok(dict(vec![("state", s(&state))])),
    }
}

#[path = "act_status.rs"]
mod status;
pub(crate) use status::{status_reads, status_view};

fn lock_method(method: &str) -> Option<&'static str> {
    Some(match method {
        "keypad" => "with the keypad",
        "mobile" => "from the app",
        "manual" | "thumbturn" => "by hand",
        "key" => "with a key",
        "auto" | "autolock" => "on its own",
        _ => return None,
    })
}

/// `_epoch(value)`.
pub fn epoch(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => Some(py::as_f64(v)),
        Some(Value::Str(t)) if !t.is_empty() => {
            let replaced = lossy(t).replace('Z', "+00:00");
            crate::pytime::iso_timestamp(&pyjson::str_of(&replaced))
        }
        _ => None,
    }
}

/// `_local_iso(ts)`.
pub fn local_iso(ts: f64) -> Result<String, PyErr> {
    Ok(crate::pytime::from_timestamp(ts)?.local().isoformat(true))
}

fn lock_history(rest: &Rest, spec: &Value, summary: Value) -> Result<Value, PyErr> {
    let entity = getv(spec, "history_entity")?;
    if !entity.truthy() {
        return Ok(summary);
    }
    let raw = or_dict(rest.state(&text(&entity))?.as_ref());
    let state = py::text_or_empty(get(&raw, "state")?);
    if matches!(
        state.to_lowercase().as_str(),
        "" | "unknown" | "unavailable" | "none"
    ) {
        return Ok(summary);
    }
    let attrs = or_dict(get(&raw, "attributes")?);
    let mut stamp = epoch(get(&attrs, "timestamp")?);
    if let Some(t) = stamp {
        if t > 1e12 {
            stamp = Some(t / 1000.0);
        }
    }
    let event = py::lower(&py::strip(state.split(" by ").next().unwrap_or("")));
    let user = match get(&attrs, "user")? {
        Some(v) if v.truthy() => v.clone(),
        _ => Value::Null,
    };
    let kind = match get(&attrs, "event_type")? {
        Some(v) if v.truthy() => Some(py::lower(&py::strip(&text(v)))),
        _ => None,
    };
    let at = match stamp {
        Some(t) => Some(local_iso(t)?),
        None => None,
    };
    // spoken_last_event
    let who = if user.truthy() {
        text(&user)
    } else if !event.is_empty() {
        event.clone()
    } else {
        "someone".to_string()
    };
    let mut parts = vec![who];
    let method = py::lower(&py::strip(kind.as_deref().unwrap_or("")));
    if !method.is_empty() {
        parts.push(
            lock_method(&method.replace(' ', ""))
                .map_or(format!("with the {method}"), str::to_string),
        );
    }
    if let Some(at) = &at {
        let hour: i64 = at[11..13].parse().unwrap_or(0);
        let minute: i64 = at[14..16].parse().unwrap_or(0);
        let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
        parts.push(format!("at {h12}:{minute:02}"));
    }
    let last = dict(vec![
        ("event", s(&event)),
        ("user", user),
        ("type", py::opt_s(kind.as_deref())),
        ("at", py::opt_s(at.as_deref())),
        ("spoken", s(&parts.join(", "))),
    ]);
    let mut out = summary;
    set(&mut out, "last_event", last);
    Ok(out)
}

fn lock_battery(rest: &Rest, spec: &Value, summary: Value) -> Result<Value, PyErr> {
    let entity = getv(spec, "battery_entity")?;
    if !entity.truthy() || py::has(&summary, "battery") {
        return Ok(summary);
    }
    let raw = or_dict(rest.state(&text(&entity))?.as_ref());
    let state = getv(&raw, "state")?;
    let level = match &state {
        Value::Str(t) => crate::argparse::py_float(&lossy(t)),
        Value::Int(_) | Value::Float(_) | Value::Bool(_) => Some(py::as_f64(&state)),
        _ => None,
    };
    let Some(level) = level else {
        return Ok(summary);
    };
    if level.is_nan() {
        return Ok(summary);
    }
    let mut out = summary;
    set(&mut out, "battery", int(round_int(level)?));
    Ok(out)
}

#[path = "act_climate.rs"]
mod climate; // A thermostat setpoint
#[path = "act_plan.rs"]
mod plan;
use plan::{plan_act, undo_for};

/// The REST client for one call: the group's, or a new one from the map (token_for may SystemExit).
pub(crate) fn rest_for(ctx: &mut Ctx, home: &Value) -> Result<Rest, PyErr> {
    let url = crate::upstream_url(home)?;
    let token = crate::token_for(ctx, home)?;
    Ok(Rest::new(&url, &token))
}

fn refuse(base: &mut Value, items: Vec<(&str, Value)>) {
    for (k, v) in items {
        set(base, k, v);
    }
}

fn refuse_with(base: &mut Value, items: Vec<(&str, Value)>, code: i32) -> i32 {
    refuse(base, items);
    code
}

/// `act_one(...)`: one verb on one subject -> (receipt, exit code).
#[allow(clippy::too_many_arguments)]
pub(crate) fn act_one(
    ctx: &mut Ctx,
    home: &Value,
    subject_text: &str,
    verb: &str,
    value: Option<Value>,
    policy: &Policy,
    upstream: &Upstream,
    confirmed: bool,
    confirm_code: Option<&str>,
    query: Option<&str>,
) -> Result<(Value, i32), PyErr> {
    let (subject, candidates, matched, fuzzy) =
        resolve_subject_full(home, subject_text, Some(verb))?;
    let mut base = dict(vec![
        ("ok", Value::Bool(false)),
        ("subject", s(subject.as_deref().unwrap_or(subject_text))),
        ("verb", s(verb)),
        ("value", value.clone().unwrap_or(Value::Null)),
        ("owner", py::opt_s(policy.owner.as_deref())),
        ("resolver", resolver_of(matched)),
    ]);
    if let Some(f) = &fuzzy {
        set(&mut base, "subject_fuzzy", f.trace());
    }
    // A TV's own light or setting is not a house subject (crate::tv_feature).
    if let Some(items) = crate::tv_feature::refusal(subject_text, matched) {
        refuse(&mut base, items);
        return Ok((base, 2));
    }
    let Some(subject) = subject else {
        let (error, reason) = if fuzzy.is_some() {
            (
                format!("{} is close to several subjects", py::repr(subject_text)),
                "ambiguous_subject",
            )
        } else {
            // A room and a kind the map has none of says so.
            let unmapped = crate::resolve::unmapped_note(home, subject_text)?;
            (
                format!("unknown subject {}{unmapped}", py::repr(subject_text)),
                "unknown_subject",
            )
        };
        refuse(
            &mut base,
            vec![
                ("error", s(&error)),
                ("reason", s(reason)),
                ("candidates", py::list_s(&candidates)),
            ],
        );
        return Ok((base, 2));
    };
    let spec = subject_spec(home, &subject).unwrap_or(Value::Null);
    let kind_v = py::get_or(&spec, "kind", s("other"))?;
    let kind = kind_of(&spec)?;
    set(&mut base, "kind", kind_v.clone());
    let verbs = kind_verbs(home, &kind);
    set(&mut base, "verbs", py::list_s(&verbs));
    let kind_shown = text(&kind_v);
    // `status` is a read; every kind but person and camera answers it, whatever its verbs.
    let reads = verb == "status" && status_reads(&kind);
    if verbs.is_empty() && !reads {
        refuse(
            &mut base,
            vec![
                (
                    "error",
                    s(&format!("{subject} ({kind_shown}) takes no verbs")),
                ),
                ("reason", s("kind_not_actionable")),
            ],
        );
        return Ok((base, 2));
    }
    // A lock keeps the owner's kind gate for its status too; the other kinds' status reads are not gated by it.
    if !policy.allow_kinds.contains(&kind) && (!reads || kind == "lock") {
        refuse(
            &mut base,
            vec![
                (
                    "error",
                    s(&format!(
                        "{kind_shown} verbs are not allowed by the gateway's policy"
                    )),
                ),
                ("reason", s("kind_not_allowed")),
                ("tier", s("deny")),
            ],
        );
        return Ok((base, 2));
    }
    let has_code = confirm_code.is_some_and(|c| !py::strip(c).is_empty());
    let takes = |v: &str| verbs.iter().any(|x| x == v) || (reads && v == "status");
    if verb == "unlock" && takes(verb) && !(confirmed && has_code) {
        refuse(
            &mut base,
            vec![
                (
                    "error",
                    s(&format!(
                        "{subject} {verb} needs a confirm code the operator spoke"
                    )),
                ),
                ("reason", s("confirmation_required")),
                ("requires", s("confirm_code")),
                ("tier", s("confirm")),
            ],
        );
        return Ok((base, 2));
    }
    // A read changes nothing: no hazard mark and no confirmation (hazard or owner list) stands between the operator
    // and a state.
    let hazard = if reads {
        None
    } else {
        home::subject_hazard(home, &subject, &spec)?
    };
    if let Some(h) = &hazard {
        set(&mut base, "hazard", s(h));
        set(&mut base, "hazard_class", s("H2"));
        set(
            &mut base,
            "hazard_direction",
            s(home::hazard_direction(verb)),
        );
    }
    let needs_confirmation = !reads
        && (policy.confirm_subjects.contains(&subject) || verb == "unlock" || hazard.is_some());
    if let Some(h) = &hazard {
        if !confirmed {
            refuse(&mut base, vec![
                ("error", s(&format!("{subject} switches a hazard ({h}); it needs the operator's confirmation"))),
                ("reason", s("confirmation_required")),
                ("confirm_reason", s("hazard_confirm_required")),
                ("tier", s("confirm")),
            ]);
            return Ok((base, 2));
        }
    }
    if needs_confirmation && !confirmed {
        refuse(
            &mut base,
            vec![
                (
                    "error",
                    s(&format!("{subject} needs the operator's confirmation")),
                ),
                ("reason", s("confirmation_required")),
                ("tier", s("confirm")),
            ],
        );
        return Ok((base, 2));
    }
    if !takes(verb) {
        refuse(
            &mut base,
            vec![
                (
                    "error",
                    s(&format!(
                        "{subject} ({kind_shown}) does not take {}",
                        py::repr(verb)
                    )),
                ),
                ("reason", s("unknown_verb")),
            ],
        );
        return Ok((base, 2));
    }
    let mut value = value;
    if verb == "brightness" || verb == "volume" {
        let in_range = match &value {
            None | Some(Value::Null) => false,
            Some(v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => {
                let x = py::as_f64(v);
                (0.0..=100.0).contains(&x)
            }
            Some(other) => {
                return Err(py::type_error(format!(
                    "'<=' not supported between instances of 'int' and '{}'",
                    other.type_name()
                )))
            }
        };
        if !in_range {
            refuse(
                &mut base,
                vec![
                    ("error", s(&format!("{verb} needs a value 0-100"))),
                    ("reason", s("bad_value")),
                ],
            );
            return Ok((base, 2));
        }
        let entity = text(&py::get_or(&spec, "entity", Value::Null)?);
        let asked = value.as_ref().map_or(0.0, py::as_f64);
        if let Some((error, max)) = (verb == "volume" && kind == "media_player")
            .then(|| ceiling::over(ctx, &entity, asked))
            .flatten()
        {
            let words = vec![("error", s(&error)), ("reason", s("volume_ceiling"))];
            refuse(&mut base, [words, vec![("max_volume", int(max))]].concat());
            return Ok((base, 2));
        }
    } else if climate::is_setpoint(verb) {
        if let Some(error) = climate::value_problem(verb, value.as_ref()) {
            refuse(
                &mut base,
                vec![("error", s(&error)), ("reason", s("bad_value"))],
            );
            return Ok((base, 2));
        }
    } else {
        set(&mut base, "value", Value::Null);
        value = None;
    }
    let mut stream: Option<String> = None;
    if verb == "play_station" {
        let problem = radio::query_error(query);
        let trimmed: String = py::strip(query.unwrap_or(""))
            .chars()
            .take(radio::QUERY_MAX)
            .collect();
        set(
            &mut base,
            "query",
            if trimmed.is_empty() {
                Value::Null
            } else {
                s(&trimmed)
            },
        );
        if let Some(p) = problem {
            refuse(
                &mut base,
                vec![("error", s(&p)), ("reason", s("bad_query"))],
            );
            return Ok((base, 2));
        }
        let mut browser = radio::Browser::new(
            ctx.env("VULPINE_HOMECTL_RADIO_HOSTS"),
            ctx.env("VULPINE_HOMECTL_RADIO_SCHEME"),
        );
        let outcome: Result<Option<Value>, radio::Unreachable> = (|| {
            let rows = browser.search(&trimmed)?;
            let Some(row) = radio::pick(&rows) else {
                return Ok(None);
            };
            Ok(Some(row))
        })();
        let row = match outcome {
            Ok(Some(row)) => row,
            Ok(None) => {
                refuse(
                    &mut base,
                    vec![
                        (
                            "error",
                            s(&format!("no station matches {}", py::repr(&trimmed))),
                        ),
                        ("reason", s("no_station")),
                    ],
                );
                return Ok((base, 1));
            }
            Err(radio::Unreachable(msg)) => {
                refuse(
                    &mut base,
                    vec![("error", s(&msg)), ("reason", s("station_unreachable"))],
                );
                return Ok((base, 3));
            }
        };
        let summary = radio::summary(&row)?;
        let name = summary.get("name").map(text).unwrap_or_default();
        set(&mut base, "station", summary);
        stream = radio::stream(&row);
        if stream.is_none() {
            refuse(
                &mut base,
                vec![
                    ("error", s(&format!("{name} has no web stream"))),
                    ("reason", s("station_unreachable")),
                ],
            );
            return Ok((base, 3));
        }
        if let Some(id) = radio::uuid(&row) {
            browser.click(&id);
        }
    }
    set(
        &mut base,
        "tier",
        s(if needs_confirmation {
            "confirm"
        } else {
            "auto"
        }),
    );
    if needs_confirmation {
        set(&mut base, "confirmed", Value::Bool(true));
    }
    let entity = text(py::index(&spec, "entity")?);
    let owned;
    let rest: &Rest = match upstream {
        Upstream::Shared(r) => r,
        Upstream::PerCall => match rest_for(ctx, home) {
            Ok(r) => {
                owned = r;
                &owned
            }
            Err(e) => return upstream_failure(base, e),
        },
    };
    let step = measure(
        ctx,
        home,
        rest,
        &mut base,
        &subject,
        &spec,
        &kind,
        verb,
        &value,
        &entity,
        stream.as_deref(),
        policy,
    );
    let Measured {
        before,
        after,
        met,
        expected,
        ack_ms,
        changed,
    } = match step {
        Ok(Step::Done(code)) => return Ok((base, code)),
        Ok(Step::Measured(m)) => m,
        Err(e) => return upstream_failure(base, e),
    };
    let mut b = base;
    set(&mut b, "changed", int(changed as i64));
    set(&mut b, "after", after.clone());
    let ack = |detail: &str, source: &str| {
        dict(vec![
            ("source", s(source)),
            ("detail", s(detail)),
            ("ms", int(ack_ms)),
        ])
    };
    match &expected {
        None => {
            let (source, detail) = if changed > 0 {
                ("measured", "changed_states")
            } else {
                ("estimated", "scene_activated")
            };
            set(&mut b, "ack", ack(detail, source));
        }
        Some(exp) => {
            let after_state = text(after.get("state").unwrap_or(&Value::Null));
            if met {
                let detail = if b.get("ack").and_then(|ack| ack.get("detail"))
                    == Some(&s("station_read_back"))
                {
                    "station_read_back"
                } else if py::py_eq(&after, &before) {
                    "already_there"
                } else {
                    "state_read_back"
                };
                set(&mut b, "ack", ack(detail, "measured"));
            } else if kind == "lock" && LOCK_TRANSIT.contains(&after_state.as_str()) {
                set(&mut b, "ack", ack("in_transit", "measured"));
                set(
                    &mut b,
                    "note",
                    s(&format!(
                        "{subject} is still {after_state}; it reports when it finishes"
                    )),
                );
            } else {
                set(&mut b, "ack", ack("no_change", "measured"));
                set(
                    &mut b,
                    "error",
                    s(&format!(
                        "{subject} did not reach {} (still {})",
                        expected_repr(exp),
                        pyjson::repr(&after)
                    )),
                );
                set(&mut b, "reason", s("no_effect"));
                return Ok((b, 1));
            }
        }
    }
    set(&mut b, "ok", Value::Bool(true));
    set(&mut b, "undo", undo_for(&kind, verb, &before));
    Ok((b, 0))
}

struct Measured {
    before: Value,
    after: Value,
    met: bool,
    expected: Expected,
    ack_ms: i64,
    changed: usize,
}

enum Step {
    Done(i32),
    Measured(Measured),
}

/// The `try:` block of `act_one`: read before, refuse what the subject cannot do, call, read back until settled.
#[allow(clippy::too_many_arguments)]
fn measure(
    ctx: &mut Ctx,
    home: &Value,
    rest: &Rest,
    b: &mut Value,
    subject: &str,
    spec: &Value,
    kind: &str,
    verb: &str,
    value: &Option<Value>,
    entity: &str,
    stream: Option<&str>,
    policy: &Policy,
) -> Result<Step, PyErr> {
    let Some(mut before_raw) = rest.state(entity)? else {
        refuse(
            b,
            vec![
                ("error", s(&format!("{subject} is not present upstream"))),
                ("reason", s("subject_missing_upstream")),
            ],
        );
        return Ok(Step::Done(1));
    };
    // Refused on the before read, after the bounded wait, with no call and no settle. A status read still reads it.
    if verb != "status" {
        before_raw = unavailable::wait_for_return(ctx, rest, entity, before_raw)?;
    }
    let mut before = summarize_state(kind, Some(&before_raw))?;
    if verb != "status" && unavailable::is_unavailable(&before_raw) {
        return Ok(unavailable::refusal(b, subject, before));
    }
    if kind == "lock" {
        before = lock_battery(rest, spec, before)?;
        if verb == "status" {
            before = lock_history(rest, spec, before)?;
        }
    }
    set(b, "before", before.clone());
    let capable = subject_verbs(home, kind, Some(&before_raw))?;
    if verb == "status" && status_reads(kind) {
        before = status_view(entity, kind, &before_raw, before)?;
        set(b, "before", before.clone());
    } else if !capable.iter().any(|v| v == verb) {
        let what = if verb == "brightness" { "dim" } else { verb };
        refuse(
            b,
            vec![
                (
                    "error",
                    s(&format!(
                        "{subject} cannot {what}; it takes {}",
                        capable.join(", ")
                    )),
                ),
                ("reason", s("unsupported_feature")),
                ("feature", s(verb)),
                ("verbs", py::list_s(&capable)),
            ],
        );
        return Ok(Step::Done(2));
    }
    let ack0 = |detail: &str| {
        dict(vec![
            ("source", s("measured")),
            ("detail", s(detail)),
            ("ms", int(0)),
        ])
    };
    if verb == "status" {
        refuse(
            b,
            vec![
                ("ok", Value::Bool(true)),
                ("changed", int(0)),
                ("after", before.clone()),
                ("ack", ack0("read_only")),
                ("undo", Value::Null),
            ],
        );
        return Ok(Step::Done(0));
    }
    let wanted = match climate::is_setpoint(verb) {
        false => value.clone(),
        true => match climate::target(
            subject,
            verb,
            value.as_ref().map_or(0.0, py::as_f64),
            &before_raw,
        )? {
            Ok(t) => Some(py::float(t)),
            Err(items) => return Ok(Step::Done(refuse_with(b, items, 2))),
        },
    };
    let (domain, service, data, expected) = plan_act(kind, verb, &wanted, entity, &before, stream)?;
    if verb != "play_station" && expected_met(&expected, &before) {
        refuse(
            b,
            vec![
                ("ok", Value::Bool(true)),
                ("changed", int(0)),
                ("after", before.clone()),
                ("ack", ack0("already_there")),
                ("reason", s("already_satisfied")),
                ("already_satisfied", Value::Bool(true)),
                ("undo", undo_for(kind, verb, &before)),
            ],
        );
        return Ok(Step::Done(0));
    }
    let started = ctx.clock.monotonic();
    let changed = rest.call(&domain, &service, &data)?;
    set(b, "changed", int(changed.len() as i64));
    let deadline = started + policy.settle_s.max(0.0);
    let (after, met) = loop {
        let raw_after = rest.state(entity)?;
        let mut after = summarize_state(kind, raw_after.as_ref())?;
        if kind == "lock" {
            after = lock_battery(rest, spec, after)?;
        }
        let met = expected_met(&expected, &after);
        // Generic "playing" is not evidence of the selected station (the receiver may
        // still be playing its previous source). Keep URLs private; only the closed
        // ack detail crosses the existing adapter boundary.
        let station_confirmed = verb == "play_station"
            && met
            && stream.is_some_and(|wanted| {
                raw_after
                    .as_ref()
                    .and_then(|raw| raw.get("attributes"))
                    .and_then(|attrs| attrs.get("media_content_id"))
                    .is_some_and(|content| py::py_eq(content, &s(wanted)))
            });
        if station_confirmed {
            set(b, "ack", ack0("station_read_back"));
        }
        if (met && (verb != "play_station" || station_confirmed)) || expected.is_none() {
            break (after, met);
        }
        let now = ctx.clock.monotonic();
        let state = text(after.get("state").unwrap_or(&Value::Null));
        let in_transit = kind == "lock" && LOCK_TRANSIT.contains(&state.as_str());
        if now >= deadline && !(in_transit && now < started + LOCK_SETTLE_S) {
            break (after, met);
        }
        ctx.clock.sleep(0.25);
    };
    let ack_ms = ((ctx.clock.monotonic() - started) * 1000.0).trunc() as i64;
    Ok(Step::Measured(Measured {
        before,
        after,
        met,
        expected,
        ack_ms,
        changed: changed.len(),
    }))
}

pub(crate) fn upstream_failure(mut base: Value, e: PyErr) -> Result<(Value, i32), PyErr> {
    if e.is_permission() {
        refuse(
            &mut base,
            vec![("error", s(&e.msg)), ("reason", s("upstream_refused"))],
        );
        return Ok((base, 1));
    }
    if e.is_oserror() || e.is_connection_error() || e.is_value_error() {
        refuse(
            &mut base,
            vec![
                ("error", s(&e.named())),
                ("reason", s("upstream_unreachable")),
            ],
        );
        return Ok((base, 3));
    }
    Err(e)
}
