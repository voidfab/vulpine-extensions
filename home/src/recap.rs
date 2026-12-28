//! `homectl recap`: the window (`--since` / `--until`), the upstream's logbook and history reduced
//! to one bounded table keyed by subject, and the low-battery line.

use crate::act::{epoch, local_iso};
use crate::cmds::{iso_time_prefix, Args};
use crate::ha::HomeAssistant;
use crate::home::{self, by_entity, load_map};
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, int, or_dict, s, set, text};
use crate::pyjson::{self, lossy, str_of, Value};
use crate::pytime::{self, Aware};
use crate::{dumps, print, token_for, upstream, upstream_url, Ctx};

const US: i64 = 1_000_000;
const MAX_WINDOW_US: i64 = 7 * 86_400 * US;

/// `parse_since(text, now)`; `Err(Ok(msg))` is the ValueError, `Err(Err(e))` anything else.
fn parse_since(raw: &str, now: Aware) -> Result<Result<Aware, String>, PyErr> {
    let t = py::strip(raw);
    let lowered = py::lower(&t);
    let start = if let Some((amount, unit)) = amount_unit(&lowered) {
        let factor = match unit {
            'm' => 60 * US,
            'h' => 3600 * US,
            _ => 86_400 * US,
        };
        let delta = pytime::timedelta_us(amount, factor)?;
        pytime::minus(now, delta)?
    } else {
        let replaced = t.replace('Z', "+00:00");
        let Some((wall, offset)) = pytime::fromisoformat(&str_of(&replaced)) else {
            return Ok(Err(format!(
                "--since {}: expected 90m, 3h, 2d or an ISO time",
                py::repr(&t)
            )));
        };
        match offset {
            Some(off) => Aware {
                us: wall - off,
                off,
            },
            None => {
                let utc = pytime::naive_local_us(wall).unwrap_or(wall);
                Aware::utc(utc).local()
            }
        }
    };
    if now.us - start.us > MAX_WINDOW_US {
        return Ok(Err(format!(
            "--since {} reaches back more than 7 days",
            py::repr(&t)
        )));
    }
    if start.us >= now.us {
        return Ok(Err(format!("--since {} is not in the past", py::repr(&t))));
    }
    Ok(Ok(start))
}

/// `re.fullmatch(r"(\d+(?:\.\d+)?)\s*([mhd])", text)`: the amount (Python's `float()` of the digits) and the unit.
fn amount_unit(text: &str) -> Option<(f64, char)> {
    let c: Vec<char> = text.chars().collect();
    let unit = *c.last()?;
    if !matches!(unit, 'm' | 'h' | 'd') {
        return None;
    }
    let mut end = c.len() - 1;
    while end > 0 && py::is_space(c[end - 1]) {
        end -= 1;
    }
    let number: String = c[..end].iter().collect();
    let (int_part, frac) = match number.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (number.as_str(), None),
    };
    let all_digits = |p: &str| !p.is_empty() && p.chars().all(py::is_digit_re);
    if !all_digits(int_part) || frac.is_some_and(|f| !all_digits(f)) {
        return None;
    }
    let amount = crate::argparse::py_float(&number)?;
    Some((amount, unit))
}

fn recap_state(kind: &Value, raw: Option<&str>, fired: &str) -> String {
    let state = raw.unwrap_or("").to_string();
    let kind = match kind {
        Value::Str(k) => lossy(k),
        _ => String::new(),
    };
    match kind.as_str() {
        "media_player" => home::media_state(Some(&state)).to_string(),
        "scene" if iso_time_prefix(&state) => "activated".to_string(),
        "camera" if iso_time_prefix(&state) => fired.to_string(),
        _ => state,
    }
}

fn recap_cause(entry: &Value) -> Result<Option<&'static str>, PyErr> {
    let is = |v: Option<&Value>, want: &str| matches!(v, Some(Value::Str(t)) if lossy(t) == want);
    let event_type = get(entry, "context_event_type")?;
    let domain = get(entry, "context_domain")?;
    Ok(
        if is(event_type, "automation_triggered") || is(domain, "automation") {
            Some("automation")
        } else if is(event_type, "script_started") || is(domain, "script") {
            Some("script")
        } else if is(event_type, "call_service") {
            Some("service")
        } else {
            None
        },
    )
}

/// Python's `seq[-n:]`.
fn tail<T: Clone>(items: &[T], n: i64) -> Vec<T> {
    if n == 0 {
        return items.to_vec();
    }
    if n > 0 {
        let n = usize::try_from(n).unwrap_or(usize::MAX).min(items.len());
        return items[items.len() - n..].to_vec();
    }
    let skip = (n.unsigned_abs() as usize).min(items.len());
    items[skip..].to_vec()
}

/// Python's `seq[:n]`.
fn head<T: Clone>(items: &[T], n: i64) -> Vec<T> {
    if n >= 0 {
        return items[..usize::try_from(n).unwrap_or(usize::MAX).min(items.len())].to_vec();
    }
    let cut = (n.unsigned_abs() as usize).min(items.len());
    items[..items.len() - cut].to_vec()
}

type Change = (f64, String, Option<&'static str>);

#[allow(clippy::too_many_arguments)]
fn recap_rows(
    home: &Value,
    logbook: &[Value],
    history: &Value,
    start: Aware,
    end: Aware,
    limit: i64,
    per_subject: i64,
) -> Result<Value, PyErr> {
    let (t0, t1) = (start.timestamp(), end.timestamp());
    let owned = by_entity(home);
    let mut causes: Vec<(String, Vec<Change>)> = Vec::new();
    for entry in logbook {
        let entity = getv(entry, "entity_id")?;
        let when = epoch(get(entry, "when")?);
        let Value::Str(e) = &entity else { continue };
        let e = lossy(e);
        if !owned.iter().any(|(k, _)| *k == e) {
            continue;
        }
        let Some(when) = when.filter(|w| t0 < *w && *w <= t1) else {
            continue;
        };
        let row = (when, text(&getv(entry, "state")?), recap_cause(entry)?);
        match causes.iter_mut().find(|(k, _)| *k == e) {
            Some(slot) => slot.1.push(row),
            None => causes.push((e, vec![row])),
        }
    }
    let cause_of = |entity: &str, when: f64, state: &str| -> Option<&'static str> {
        causes
            .iter()
            .find(|(k, _)| k == entity)
            .and_then(|(_, rows)| {
                rows.iter()
                    .find(|(at, st, _)| st == state && (at - when).abs() <= 2.0)
            })
            .and_then(|(_, _, c)| *c)
    };
    let mut sorted_owned = owned.clone();
    sorted_owned.sort_by(|a, b| a.1 .0.cmp(&b.1 .0));
    let mut rows: Vec<(f64, Value)> = Vec::new();
    let mut quiet: Vec<String> = Vec::new();
    for (entity, (subject, spec)) in &sorted_owned {
        let kind = py::get_or(spec, "kind", s("other"))?;
        let thing = entity.split_once('.').map_or("", |(_, t)| t);
        let fired = match get(spec, "event")? {
            Some(v) if v.truthy() => text(v),
            _ => ["ding", "motion"]
                .iter()
                .find(|w| thing.contains(*w))
                .map_or("event".to_string(), |w| w.to_string()),
        };
        let mut start_state: Option<String> = None;
        let mut changes: Vec<Change> = Vec::new();
        let points = match get(history, entity)? {
            Some(p) if p.truthy() => py::iter(p)?,
            _ => Vec::new(),
        };
        if !points.is_empty() {
            let mut previous: Option<String> = None;
            for point in &points {
                let stamp = match get(point, "lc")? {
                    Some(v) => Some(v.clone()),
                    None => get(point, "lu")?.cloned(),
                };
                let when = epoch(stamp.as_ref());
                let raw = match get(point, "s")? {
                    Some(v) => v.clone(),
                    None => getv(point, "state")?,
                };
                let Some(when) = when else { continue };
                if raw == Value::Null || when > t1 {
                    continue;
                }
                let raw = text(&raw);
                if when <= t0 {
                    start_state = Some(raw.clone());
                    previous = Some(raw);
                    continue;
                }
                if previous.as_deref() == Some(raw.as_str()) {
                    continue;
                }
                let cause = cause_of(entity, when, &raw);
                changes.push((when, raw.clone(), cause));
                previous = Some(raw);
            }
        } else {
            changes = causes
                .iter()
                .find(|(k, _)| k == entity)
                .map(|(_, r)| r.clone())
                .unwrap_or_default();
            changes.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
        }
        if changes.is_empty() {
            quiet.push(subject.clone());
            continue;
        }
        let recent = tail(&changes, per_subject);
        let mut recent_rows = Vec::new();
        for (when, state, cause) in &recent {
            let mut r = dict(vec![
                ("at", s(&local_iso(*when)?)),
                ("state", s(&recap_state(&kind, Some(state), &fired))),
            ]);
            if let Some(c) = cause {
                set(&mut r, "cause", s(c));
            }
            recent_rows.push(r);
        }
        let first = &changes[0];
        let last = &changes[changes.len() - 1];
        let row = dict(vec![
            ("subject", s(subject)),
            ("kind", kind.clone()),
            ("room", getv(spec, "room")?),
            ("label", getv(spec, "label")?),
            ("changes", int(changes.len() as i64)),
            (
                "start_state",
                match &start_state {
                    Some(st) => s(&recap_state(&kind, Some(st), &fired)),
                    None => Value::Null,
                },
            ),
            ("last_state", s(&recap_state(&kind, Some(&last.1), &fired))),
            ("first_change_at", s(&local_iso(first.0)?)),
            ("last_change_at", s(&local_iso(last.0)?)),
            ("recent", Value::List(recent_rows)),
            (
                "recent_truncated",
                Value::Bool(changes.len() > recent.len()),
            ),
        ]);
        rows.push((last.0, row));
    }
    rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    quiet.sort();
    let total: i64 = rows
        .iter()
        .map(|(_, r)| match r.get("changes") {
            Some(Value::Int(n)) => n.parse::<i64>().unwrap_or(0),
            _ => 0,
        })
        .sum();
    let window = py::py_round((t1 - t0) / 60.0);
    let changed = rows.len() as i64;
    let row_values: Vec<Value> = rows.into_iter().map(|(_, r)| r).collect();
    Ok(dict(vec![
        ("ok", Value::Bool(true)),
        ("source", py::get_or(&upstream(home)?, "source", s("ha"))?),
        ("since", s(&start.local().isoformat(true))),
        ("until", s(&end.local().isoformat(true))),
        ("window_min", int(window)),
        ("subjects", Value::List(head(&row_values, limit))),
        ("changed_subjects", int(changed)),
        ("total_changes", int(total)),
        ("truncated", Value::Bool(changed > limit)),
        ("quiet", py::list_s(&head(&quiet, limit))),
        ("quiet_total", int(quiet.len() as i64)),
    ]))
}

// ---------------------------------------------------------------- the low-battery line

/// `_HEXISH.match(word)`.
fn hexish(word: &str) -> bool {
    let w = word.strip_suffix('\n').unwrap_or(word);
    w.chars().count() >= 4
        && w.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        && w.chars().any(|c| c.is_ascii_digit())
        && w.chars().any(|c| ('a'..='f').contains(&c))
}

/// `_spoken_device(text)`.
fn spoken_device(raw: &str) -> String {
    py::split_runs(&py::lower(&py::strip(raw)), |c| {
        py::is_space(c) || c == '_' || c == '-'
    })
    .into_iter()
    .filter(|w| !w.is_empty() && !hexish(w))
    .collect::<Vec<_>>()
    .join(" ")
}

/// Does `(\s+battery(\s+(level|low|state))?)+\s*$` (ignoring case) match at `at`?
fn tail_matches(c: &[char], at: usize) -> bool {
    fn word(c: &[char], at: usize, w: &str) -> Option<usize> {
        let mut i = at;
        for l in w.chars() {
            if i >= c.len() || !py::ci_eq(c[i], l) {
                return None;
            }
            i += 1;
        }
        Some(i)
    }
    fn spaces(c: &[char], at: usize) -> usize {
        let mut i = at;
        while i < c.len() && py::is_space(c[i]) {
            i += 1;
        }
        i
    }
    fn unit(c: &[char], at: usize, first: bool) -> bool {
        let after_ws = spaces(c, at);
        if after_ws == at {
            // `\s*$` after at least one unit
            return !first && py::at_end(c, at);
        }
        let Some(after_battery) = word(c, after_ws, "battery") else {
            return !first && (after_ws == c.len() || py::at_end(c, after_ws));
        };
        // with the optional suffix, then without it
        let ws2 = spaces(c, after_battery);
        if ws2 > after_battery {
            for w in ["level", "low", "state"] {
                if let Some(end) = word(c, ws2, w) {
                    if unit(c, end, false) {
                        return true;
                    }
                }
            }
        }
        unit(c, after_battery, false)
    }
    unit(c, at, true)
}

/// `_BATTERY_TAIL.sub("", text)`.
fn strip_battery_tail(raw: &str) -> String {
    let c: Vec<char> = raw.chars().collect();
    for at in 0..c.len() {
        if py::is_space(c[at]) && tail_matches(&c, at) {
            return c[..at].iter().collect();
        }
    }
    raw.to_string()
}

fn battery_noun(device: &Value, siblings: &[String]) -> Result<Option<&'static str>, PyErr> {
    let model = py::text_or_empty(get(device, "model")?);
    let name = py::text_or_empty(get(device, "name")?);
    let described = py::lower(&format!("{model} {name}"));
    let has_domain = |d: &str| siblings.iter().any(|e| e.split('.').next() == Some(d));
    if described.contains("doorbell") {
        return Ok(Some("doorbell"));
    }
    if has_domain("lock") {
        return Ok(Some("lock"));
    }
    if has_domain("camera") || py::has_word(&described, "cam") || py::has_word(&described, "camera")
    {
        return Ok(Some("camera"));
    }
    Ok(None)
}

fn battery_name(
    entity: &str,
    friendly: Option<&Value>,
    home: &Value,
    registry: &Value,
) -> Result<String, PyErr> {
    for (_, spec) in home::subjects(home) {
        let battery = get(&spec, "battery_entity")?;
        if matches!(battery, Some(Value::Str(t)) if lossy(t) == entity)
            && getv(&spec, "label")?.truthy()
        {
            return Ok(spoken_device(&text(py::index(&spec, "label")?)));
        }
    }
    let entities = or_dict(get(registry, "entities")?);
    let row = or_dict(get(&entities, entity)?);
    let device_id = getv(&row, "device_id")?;
    let devices = or_dict(get(registry, "devices")?);
    let key = if device_id.truthy() {
        text(&device_id)
    } else {
        String::new()
    };
    let device = or_dict(get(&devices, &key)?);
    let base = match get(&device, "name_by_user")? {
        Some(v) if v.truthy() => Some(v.clone()),
        _ => get(&device, "name")?.cloned().filter(Value::truthy),
    };
    let Some(base) = base else {
        let f = match friendly {
            Some(v) if v.truthy() => match v {
                Value::Str(t) => lossy(t),
                other => {
                    return Err(py::type_error(format!(
                        "expected string or bytes-like object, got '{}'",
                        other.type_name()
                    )))
                }
            },
            _ => String::new(),
        };
        let name = spoken_device(&strip_battery_tail(&f));
        return Ok(if name.is_empty() {
            "a device".to_string()
        } else {
            name
        });
    };
    let mut base = spoken_device(&strip_battery_tail(&text(&base)));
    let mut siblings = Vec::new();
    for (e, r) in py::items(&entities)? {
        let e = lossy(&e);
        if py::py_eq(&getv(&r, "device_id")?, &device_id) && e != entity {
            siblings.push(e);
        }
    }
    if let Some(noun) = battery_noun(&device, &siblings)? {
        if !base.split_whitespace().any(|w| w == noun) {
            if noun == "doorbell" && base.ends_with(" door") {
                base = format!("{} doorbell", &base[..base.len() - " door".len()]);
            } else {
                base = format!("{base} {noun}");
            }
        }
    }
    Ok(if base.is_empty() {
        "a device".to_string()
    } else {
        base
    })
}

fn battery_digest(
    home: &Value,
    states: &Value,
    registry: &Value,
    now: Aware,
) -> Result<Value, PyErr> {
    let mut rows: Vec<(i64, String, Value, String)> = Vec::new();
    for raw in py::iter(states)? {
        let entity = py::text_or_empty(get(&raw, "entity_id")?);
        let attrs = or_dict(get(&raw, "attributes")?);
        if !matches!(get(&attrs, "device_class")?, Some(Value::Str(t)) if lossy(t) == "battery") {
            continue;
        }
        let domain = entity.split('.').next().unwrap_or("").to_string();
        let state = text(&getv(&raw, "state")?);
        let name = battery_name(&entity, get(&attrs, "friendly_name")?, home, registry)?;
        let row = |level: Value, word: &str| {
            dict(vec![
                ("name", s(&name)),
                ("level", level),
                ("state", s(word)),
            ])
        };
        if state == "unknown" || state == "unavailable" {
            let stamp = match get(&raw, "last_changed")? {
                Some(v) if v.truthy() => Some(v.clone()),
                _ => get(&raw, "last_updated")?.cloned(),
            };
            let Some(since) = epoch(stamp.as_ref()) else {
                continue;
            };
            let age = now.timestamp() - since;
            if age <= 86_400.0 {
                continue;
            }
            let days = (age / 86_400.0).floor() as i64;
            let span = if days <= 1 {
                "a day".to_string()
            } else {
                format!("{days} days")
            };
            rows.push((
                2,
                name.clone(),
                row(Value::Null, "silent"),
                format!("the {name} has not reported its battery for {span}"),
            ));
        } else if domain == "binary_sensor" {
            if state == "on" {
                rows.push((
                    1,
                    name.clone(),
                    row(Value::Null, "low"),
                    format!("the {name} battery is low"),
                ));
            }
        } else {
            let Some(x) = crate::argparse::py_float(&state) else {
                continue;
            };
            if x.is_nan() {
                continue;
            }
            if x.is_infinite() {
                return Err(PyErr::new(
                    "OverflowError",
                    "cannot convert float infinity to integer",
                ));
            }
            let level = py::py_round(x);
            if level >= 15 {
                continue;
            }
            let (word, said) = if level <= 0 {
                ("empty", "is empty".to_string())
            } else {
                ("low", format!("is at {level} percent"))
            };
            rows.push((
                if level <= 0 { 0 } else { 1 },
                name.clone(),
                row(int(level.max(0)), word),
                format!("the {name} battery {said}"),
            ));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let clause = rows
        .iter()
        .map(|r| r.3.clone())
        .collect::<Vec<_>>()
        .join("; ");
    Ok(dict(vec![
        (
            "clause",
            if clause.is_empty() {
                Value::Null
            } else {
                s(&clause)
            },
        ),
        (
            "devices",
            Value::List(rows.into_iter().map(|r| r.2).collect()),
        ),
    ]))
}

fn window_payload(
    kind: &str,
    start: Aware,
    end: Aware,
    entities: &[String],
) -> Vec<(&'static str, Value)> {
    let kind: &'static str = if kind == "logbook" {
        "logbook/get_events"
    } else {
        "history/history_during_period"
    };
    vec![
        ("type", s(kind)),
        ("start_time", s(&start.isoformat(false))),
        ("end_time", s(&end.isoformat(false))),
        ("entity_ids", py::list_s(entities)),
    ]
}

fn recap(
    home: &Value,
    ha: &mut HomeAssistant,
    start: Aware,
    end: Aware,
    limit: i64,
    per_subject: i64,
) -> Result<Value, PyErr> {
    let mut entities: Vec<String> = by_entity(home).into_iter().map(|(e, _)| e).collect();
    entities.sort();
    let logbook = match ha.result_or_raise(window_payload("logbook", start, end, &entities))? {
        Value::List(items) => items,
        _ => Vec::new(),
    };
    let mut payload = window_payload("history", start, end, &entities);
    payload.extend([
        ("include_start_time_state", Value::Bool(true)),
        ("significant_changes_only", Value::Bool(false)),
        ("minimal_response", Value::Bool(true)),
        ("no_attributes", Value::Bool(true)),
    ]);
    let history = match ha.result_or_raise(payload)? {
        v @ Value::Dict(_) => v,
        _ => Value::Dict(Vec::new()),
    };
    let mut out = recap_rows(home, &logbook, &history, start, end, limit, per_subject)?;
    let battery = (|| -> Result<Value, PyErr> {
        let states = ha.states()?;
        let registry = ha.registry()?;
        battery_digest(home, &states, &registry, end)
    })();
    let battery = match battery {
        Ok(v) => v,
        Err(e)
            if e.is_oserror()
                || e.is_connection_error()
                || e.is_value_error()
                || matches!(e.name.as_str(), "AttributeError" | "KeyError" | "TypeError") =>
        {
            Value::Null
        }
        Err(e) => return Err(e),
    };
    set(&mut out, "battery", battery);
    Ok(out)
}

fn int_arg(args: &Args, dest: &str, default: i64) -> i64 {
    match args.ns.int(dest) {
        Some(d) => d.parse::<i64>().unwrap_or(if d.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }),
        None => default,
    }
}

pub fn cmd_recap(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let now = ctx.clock.utcnow()?;
    let since = args.str("since").unwrap_or_else(|| "3h".to_string());
    let window = (|| -> Result<Result<(Aware, Aware), String>, PyErr> {
        let start = match parse_since(&since, now)? {
            Ok(s) => s,
            Err(m) => return Ok(Err(m)),
        };
        let end = match args.str("until").filter(|u| !u.is_empty()) {
            Some(u) => match parse_since(&u, now)? {
                Ok(e) => e,
                Err(m) => return Ok(Err(m)),
            },
            None => now,
        };
        if end.us <= start.us {
            return Ok(Err("--until must come after --since".to_string()));
        }
        Ok(Ok((start, end)))
    })()?;
    let (start, end) = match window {
        Ok(w) => w,
        Err(msg) => {
            print(&dumps(
                &dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s(&msg)),
                    ("reason", s("bad_window")),
                ]),
                None,
            ))?;
            return Ok(2);
        }
    };
    let limit = int_arg(args, "limit", 40);
    let per_subject = int_arg(args, "per_subject", 5);
    let url = upstream_url(&home)?;
    let result = token_for(ctx, &home)
        .and_then(|token| HomeAssistant::connect(&url, &token, 20.0))
        .and_then(|mut ha| recap(&home, &mut ha, start, end, limit, per_subject));
    let out = match result {
        Ok(v) => v,
        Err(e) if e.is_permission() => {
            print(&dumps(
                &dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s(&e.msg)),
                    ("reason", s("upstream_refused")),
                ]),
                None,
            ))?;
            return Ok(3);
        }
        Err(e) if e.is_oserror() || e.is_connection_error() || e.is_value_error() => {
            print(&dumps(
                &dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s(&e.named())),
                    ("reason", s("upstream_unreachable")),
                ]),
                None,
            ))?;
            return Ok(3);
        }
        Err(e) => return Err(e),
    };
    print(&dumps(&out, (!args.flag("compact")).then_some(1)))?;
    let _ = pyjson::lossy;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_battery_tail_comes_off() {
        assert_eq!(strip_battery_tail("Front Door Battery"), "Front Door");
        assert_eq!(strip_battery_tail("Front Door Battery Level"), "Front Door");
        assert_eq!(strip_battery_tail("Hall Remote Battery Low"), "Hall Remote");
        assert_eq!(strip_battery_tail("Battery"), "Battery");
        assert_eq!(strip_battery_tail("A battery x"), "A battery x");
    }

    #[test]
    fn hex_tokens_are_not_spoken() {
        assert_eq!(spoken_device("Driveway Cam a1b2c3"), "driveway cam");
        assert_eq!(spoken_device("Satellite-1 a1b2c3"), "satellite 1");
    }
}
