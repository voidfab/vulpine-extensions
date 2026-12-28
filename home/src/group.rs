//! A verb on a room's group of subjects: `act` (one subject or a plural phrase), `act_group` with
//! its rollup, `drop_container_subjects` (a room's light group left out of its own group), `undo_plan` and
//! `restore`, as the Python original has them.

use crate::act::{act_one, rest_for, Policy, Upstream};
use crate::ha::Rest;
use crate::home::subject_spec;
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, int, s, set, text};
use crate::pyjson::{lossy, Value};
use crate::resolve::{resolve_group, resolve_subject_full, resolver_of, roomless_plural, Roomless};
use crate::Ctx;

/// The one subject call's extras: the gateway's confirmation, its code, the station words.
#[derive(Clone, Copy, Default)]
pub struct Extras<'a> {
    /// The room the asking frontend is in, so a bare "the lights" has one.
    pub room: Option<&'a str>,
    pub confirmed: bool,
    pub confirm_code: Option<&'a str>,
    pub query: Option<&'a str>,
}

/// `act(...)`: one verb on one subject, or on a room's group of them.
pub fn act(
    ctx: &mut Ctx,
    home: &Value,
    subject_text: &str,
    verb: &str,
    value: Option<Value>,
    policy: &Policy,
    extras: Extras,
) -> Result<(Value, i32), PyErr> {
    let (label, kind, subjects) = resolve_group(home, subject_text, extras.room)?;
    let named = label.clone().unwrap_or_else(|| subject_text.to_string());
    // A roomless plural with matches in several rooms is asked from, never guessed (a status read
    // is no act and still answers).
    if subjects.is_empty() && verb != "status" {
        if let Some(roomless) = roomless_plural(home, subject_text, extras.room)? {
            return Ok((roomless_refusal(subject_text, verb, policy, &roomless), 2));
        }
    }
    if subjects.len() > 1 && verb == "play_station" {
        return Ok((
            dict(vec![
                ("ok", Value::Bool(false)),
                ("subject", s(&named)),
                ("verb", s(verb)),
                ("value", Value::Null),
                ("owner", py::opt_s(policy.owner.as_deref())),
                (
                    "error",
                    s(&format!(
                        "{verb} plays on one speaker; {} names several",
                        py::repr(&named)
                    )),
                ),
                ("reason", s("ambiguous_subject")),
                ("candidates", py::list_s(&subjects)),
            ]),
            2,
        ));
    }
    if subjects.len() > 1 {
        return act_group(
            ctx,
            home,
            &named,
            kind.unwrap_or("other"),
            subjects,
            verb,
            value,
            policy,
            extras.confirmed,
        );
    }
    let target = subjects
        .first()
        .cloned()
        .unwrap_or_else(|| subject_text.to_string());
    let (mut receipt, code) = act_one(
        ctx,
        home,
        &target,
        verb,
        value,
        policy,
        &Upstream::PerCall,
        extras.confirmed,
        extras.confirm_code,
        extras.query,
    )?;
    if subjects.len() == 1 && receipt.get("resolver").is_some_and(Value::truthy) {
        set(&mut receipt, "resolver", resolver_of(Some("group")));
    }
    Ok((receipt, code))
}

/// The receipt of a roomless plural: nothing acted, the rooms named, in the error too (the gateway's typed row
/// keeps `error` and `reason`, so the words the brain reads carry the room names).
fn roomless_refusal(subject_text: &str, verb: &str, policy: &Policy, roomless: &Roomless) -> Value {
    let spoken: Vec<String> = roomless.rooms.iter().map(|r| r.replace('-', " ")).collect();
    dict(vec![
        ("ok", Value::Bool(false)),
        ("subject", s(subject_text)),
        ("verb", s(verb)),
        ("value", Value::Null),
        ("owner", py::opt_s(policy.owner.as_deref())),
        (
            "error",
            s(&format!(
                "{} is in several rooms ({}) and no room was named; nothing was done. Ask the operator which room, or whether they mean all of them",
                py::repr(subject_text),
                spoken.join(", ")
            )),
        ),
        ("reason", s("ambiguous_subject")),
        ("kind", s(roomless.kind)),
        ("rooms", py::list_s(&roomless.rooms)),
        ("candidates", Value::List(Vec::new())),
    ])
}

fn shared_rest(ctx: &mut Ctx, home: &Value) -> Result<Result<Rest, PyErr>, PyErr> {
    match rest_for(ctx, home) {
        Ok(r) => Ok(Ok(r)),
        Err(e) if e.is_oserror() || e.is_value_error() => Ok(Err(e)),
        Err(e) => Err(e),
    }
}

fn rollup_numbers(results: &[Value]) -> (i64, i64, Vec<Value>) {
    let ok = |r: &Value| r.get("ok").is_some_and(Value::truthy);
    let already = results
        .iter()
        .filter(|r| {
            ok(r)
                && r.get("ack")
                    .and_then(|a| a.get("detail"))
                    .is_some_and(|d| matches!(d, Value::Str(t) if lossy(t) == "already_there"))
        })
        .count() as i64;
    let done = results.iter().filter(|r| ok(r)).count() as i64;
    let failed: Vec<Value> = results.iter().filter(|r| !ok(r)).cloned().collect();
    (already, done, failed)
}

fn failed_rows(failed: &[Value]) -> Value {
    Value::List(
        failed
            .iter()
            .map(|r| {
                dict(vec![
                    ("subject", r.get("subject").cloned().unwrap_or(Value::Null)),
                    ("reason", r.get("reason").cloned().unwrap_or(Value::Null)),
                ])
            })
            .collect(),
    )
}

fn undos(results: &[Value]) -> Value {
    let mut out = Vec::new();
    for r in results {
        if !r.get("ok").is_some_and(Value::truthy) {
            continue;
        }
        let Some(undo) = r.get("undo").filter(|u| u.truthy()) else {
            continue;
        };
        let mut row = undo.clone();
        set(
            &mut row,
            "subject",
            r.get("subject").cloned().unwrap_or(Value::Null),
        );
        out.push(row);
    }
    Value::List(out)
}

/// `act_group(...)`: the same verb on every subject of a room group -> (rollup, exit code).
#[allow(clippy::too_many_arguments)]
fn act_group(
    ctx: &mut Ctx,
    home: &Value,
    label: &str,
    kind: &str,
    subjects: Vec<String>,
    verb: &str,
    value: Option<Value>,
    policy: &Policy,
    confirmed: bool,
) -> Result<(Value, i32), PyErr> {
    let shared = match shared_rest(ctx, home)? {
        Ok(r) => r,
        Err(e) => {
            return Ok((
                dict(vec![
                    ("ok", Value::Bool(false)),
                    ("subject", s(label)),
                    ("group", s(label)),
                    ("kind", s(kind)),
                    ("verb", s(verb)),
                    ("value", value.unwrap_or(Value::Null)),
                    ("owner", py::opt_s(policy.owner.as_deref())),
                    ("error", s(&e.named())),
                    ("reason", s("upstream_unreachable")),
                ]),
                3,
            ))
        }
    };
    let (subjects, contained) = drop_container_subjects(home, subjects, &shared)?;
    let (subjects, plugs) = split_plugs(home, verb, subjects)?;
    if subjects.is_empty() && !plugs.is_empty() {
        return Ok((
            dict(vec![
                ("ok", Value::Bool(false)),
                ("subject", s(label)),
                ("group", s(label)),
                ("kind", s(kind)),
                ("verb", s(verb)),
                ("value", value.unwrap_or(Value::Null)),
                ("owner", py::opt_s(policy.owner.as_deref())),
                (
                    "error",
                    s(&format!(
                        "{label} cannot {verb}; its plugs only turn on and off"
                    )),
                ),
                ("reason", s("unsupported_feature")),
                ("feature", s(verb)),
                ("skipped", py::list_s(&plugs)),
            ]),
            2,
        ));
    }
    let mut results = Vec::new();
    let mut codes = Vec::new();
    for subject in &subjects {
        let (receipt, code) = act_one(
            ctx,
            home,
            subject,
            verb,
            value.clone(),
            policy,
            &Upstream::Shared(&shared),
            confirmed,
            None,
            None,
        )?;
        results.push(receipt);
        codes.push(code);
    }
    let (already, done, failed) = rollup_numbers(&results);
    let confirm_tier = results
        .iter()
        .any(|r| matches!(r.get("tier"), Some(Value::Str(t)) if lossy(t) == "confirm"));
    let satisfied = !results.is_empty() && failed.is_empty() && done == already;
    let mut rollup = dict(vec![
        ("ok", Value::Bool(failed.is_empty())),
        ("subject", s(label)),
        ("group", s(label)),
        ("kind", s(kind)),
        ("verb", s(verb)),
        ("value", value.unwrap_or(Value::Null)),
        ("owner", py::opt_s(policy.owner.as_deref())),
        ("subjects", py::list_s(&subjects)),
        ("results", Value::List(results.clone())),
        ("acted", int(done - already)),
        ("already", int(already)),
        ("failed", failed_rows(&failed)),
        ("tier", s(if confirm_tier { "confirm" } else { "auto" })),
        ("resolver", resolver_of(Some("group"))),
        ("already_satisfied", Value::Bool(satisfied)),
        ("contained", py::list_s(&contained)),
        ("undos", undos(&results)),
    ]);
    // The rollup says `unavailable` only when every failed member is; any other failure's reason
    // (a confirmation, no effect) speaks first.
    if let Some(first) = failed
        .iter()
        .find(|r| r.get("reason") != Some(&s("unavailable")))
        .or(failed.first())
    {
        set(
            &mut rollup,
            "reason",
            first.get("reason").cloned().unwrap_or(Value::Null),
        );
        set(
            &mut rollup,
            "error",
            first.get("error").cloned().unwrap_or(Value::Null),
        );
        set(
            &mut rollup,
            "candidates",
            first
                .get("candidates")
                .cloned()
                .unwrap_or(Value::List(Vec::new())),
        );
    } else if satisfied {
        set(&mut rollup, "reason", s("already_satisfied"));
    }
    if !plugs.is_empty() {
        set(&mut rollup, "skipped", py::list_s(&plugs));
        set(&mut rollup, "note", s("the plugs only turn on and off"));
    }
    // The group acted on its available members; the ones that stayed unavailable through the
    // bounded wait are named in one clause.
    if done > 0
        && !failed.is_empty()
        && failed
            .iter()
            .all(|r| r.get("reason") == Some(&s("unavailable")))
    {
        let names: Vec<String> = failed
            .iter()
            .map(|r| py::text_or_empty(r.get("subject")))
            .collect();
        set(
            &mut rollup,
            "note",
            s(&format!("skipped {}: unavailable", names.join(", "))),
        );
    }
    let code = if failed.is_empty() {
        0
    } else {
        codes.into_iter().max().unwrap_or(0)
    };
    Ok((rollup, code))
}

/// A brightness group leaves out its switch-domain members (plugs), which only turn on and off:
/// (kept, skipped). Other verbs keep every member.
fn split_plugs(
    home: &Value,
    verb: &str,
    subjects: Vec<String>,
) -> Result<(Vec<String>, Vec<String>), PyErr> {
    if verb != "brightness" {
        return Ok((subjects, Vec::new()));
    }
    let mut kept = Vec::new();
    let mut plugs = Vec::new();
    for subject in subjects {
        let on_switch = match subject_spec(home, &subject) {
            Some(spec) => text(py::index(&spec, "entity")?).starts_with("switch."),
            None => false,
        };
        if on_switch {
            plugs.push(subject);
        } else {
            kept.push(subject);
        }
    }
    Ok((kept, plugs))
}

/// `drop_container_subjects(home, subjects, rest)`: (kept, dropped).
fn drop_container_subjects(
    home: &Value,
    subjects: Vec<String>,
    rest: &Rest,
) -> Result<(Vec<String>, Vec<String>), PyErr> {
    let mut entity_of: Vec<(String, String)> = Vec::new();
    for subject in &subjects {
        if let Some(spec) = subject_spec(home, subject) {
            let entity = text(py::index(&spec, "entity")?);
            match entity_of.iter_mut().find(|(sub, _)| sub == subject) {
                Some(slot) => slot.1 = entity,
                None => entity_of.push((subject.clone(), entity)),
            }
        }
    }
    let present: Vec<String> = entity_of.iter().map(|(_, e)| e.clone()).collect();
    let mut dropped: Vec<String> = Vec::new();
    for (subject, entity) in &entity_of {
        let raw = py::or_dict(rest.state(entity)?.as_ref());
        let attrs = py::or_dict(get(&raw, "attributes")?);
        let Some(Value::List(members)) = get(&attrs, "entity_id")?.cloned() else {
            continue;
        };
        let holds_peer = members.iter().any(|m| {
            matches!(m, Value::Str(t) if { let t = lossy(t); t != *entity && present.contains(&t) })
        });
        if holds_peer {
            dropped.push(subject.clone());
        }
    }
    if dropped.is_empty() {
        return Ok((subjects, Vec::new()));
    }
    let kept: Vec<String> = subjects
        .iter()
        .filter(|sub| !dropped.contains(sub))
        .cloned()
        .collect();
    if kept.is_empty() {
        Ok((subjects, Vec::new()))
    } else {
        Ok((kept, dropped))
    }
}

/// `undo_plan(...)`: put a set of subjects back -> (rollup, code).
pub fn undo_plan(
    ctx: &mut Ctx,
    home: &Value,
    label: &str,
    plan: &[Value],
    policy: &Policy,
) -> Result<(Value, i32), PyErr> {
    let shared = match shared_rest(ctx, home)? {
        Ok(r) => r,
        Err(e) => {
            return Ok((
                dict(vec![
                    ("ok", Value::Bool(false)),
                    ("subject", s(label)),
                    ("group", s(label)),
                    ("verb", s("undo")),
                    ("owner", py::opt_s(policy.owner.as_deref())),
                    ("error", s(&e.named())),
                    ("reason", s("upstream_unreachable")),
                ]),
                3,
            ))
        }
    };
    let mut results = Vec::new();
    let mut codes = Vec::new();
    for step in plan {
        let subject = py::strip(&py::text_or_empty(get(step, "subject")?));
        let verb = py::lower(&py::strip(&py::text_or_empty(get(step, "verb")?)));
        if subject.is_empty() || verb.is_empty() {
            results.push(dict(vec![
                ("ok", Value::Bool(false)),
                ("subject", s(&subject)),
                ("reason", s("bad_undo_step")),
            ]));
            codes.push(2);
            continue;
        }
        let value = get(step, "value")?.cloned();
        let (receipt, code) = act_one(
            ctx,
            home,
            &subject,
            &verb,
            value,
            policy,
            &Upstream::Shared(&shared),
            false,
            None,
            None,
        )?;
        results.push(receipt);
        codes.push(code);
    }
    let (already, done, failed) = rollup_numbers(&results);
    let mut subjects = Vec::new();
    for step in plan {
        subjects.push(s(&py::text_or_empty(get(step, "subject")?)));
    }
    let mut rollup = dict(vec![
        ("ok", Value::Bool(failed.is_empty())),
        ("subject", s(label)),
        (
            "group",
            if plan.len() > 1 {
                s(label)
            } else {
                Value::Null
            },
        ),
        ("verb", s("undo")),
        ("owner", py::opt_s(policy.owner.as_deref())),
        ("subjects", Value::List(subjects)),
        ("results", Value::List(results.clone())),
        ("acted", int(done - already)),
        ("already", int(already)),
        ("failed", failed_rows(&failed)),
        ("tier", s("auto")),
        ("undos", undos(&results)),
    ]);
    // The rollup says `unavailable` only when every failed member is; any other failure's reason
    // (a confirmation, no effect) speaks first.
    if let Some(first) = failed
        .iter()
        .find(|r| r.get("reason") != Some(&s("unavailable")))
        .or(failed.first())
    {
        set(
            &mut rollup,
            "reason",
            first.get("reason").cloned().unwrap_or(Value::Null),
        );
        set(
            &mut rollup,
            "error",
            first.get("error").cloned().unwrap_or(Value::Null),
        );
    }
    let code = if failed.is_empty() {
        0
    } else {
        codes.into_iter().max().unwrap_or(0)
    };
    Ok((rollup, code))
}

/// `restore(...)`: "turn the office lights back on".
pub fn restore(
    ctx: &mut Ctx,
    home: &Value,
    subject_text: &str,
    remembered: &[Value],
    policy: &Policy,
    room: Option<&str>,
) -> Result<(Value, i32), PyErr> {
    let (label, kind, mut members) = resolve_group(home, subject_text, room)?;
    let mut single: Option<String> = None;
    let mut matched: Option<&'static str> = Some("group");
    if members.is_empty() {
        let (one, _candidates, m, _fuzzy) = resolve_subject_full(home, subject_text, Some("on"))?;
        single = one;
        matched = m;
        members = single.iter().cloned().collect();
    }
    let mut plan = Vec::new();
    for step in remembered {
        if !matches!(step, Value::Dict(_)) {
            continue;
        }
        let in_members =
            matches!(step.get("subject"), Some(Value::Str(t)) if members.contains(&lossy(t)));
        if !in_members {
            continue;
        }
        let verb = py::lower(&py::strip(&py::text_or_empty(step.get("verb"))));
        if verb == "on" || verb == "brightness" {
            plan.push(step.clone());
        }
    }
    if plan.is_empty() {
        let (mut receipt, code) = act(
            ctx,
            home,
            subject_text,
            "on",
            None,
            policy,
            Extras {
                room,
                ..Extras::default()
            },
        )?;
        set(&mut receipt, "restore", s("nothing_remembered"));
        return Ok((receipt, code));
    }
    let named = label
        .clone()
        .or_else(|| single.clone())
        .unwrap_or_else(|| subject_text.to_string());
    let (mut rollup, code) = undo_plan(ctx, home, &named, &plan, policy)?;
    set(&mut rollup, "verb", s("restore"));
    set(&mut rollup, "restore", s("remembered"));
    set(&mut rollup, "remembered", int(plan.len() as i64));
    set(&mut rollup, "group", py::opt_s(label.as_deref()));
    let kind_v = match kind {
        Some(k) => s(k),
        None => {
            let spec = subject_spec(home, single.as_deref().unwrap_or(""))
                .unwrap_or(Value::Dict(Vec::new()));
            getv(&spec, "kind")?
        }
    };
    set(&mut rollup, "kind", kind_v);
    if let (Some(one), None) = (&single, &label) {
        set(&mut rollup, "subject", s(one));
    }
    set(&mut rollup, "resolver", resolver_of(matched));
    Ok((rollup, code))
}
