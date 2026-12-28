//! `homectl run` (the events-in contract, forever, or a file of recorded events replayed through the same reduction) and
//! `homectl init` (a proposed home.json from the upstream's states and registries), as the Python original has them.

use std::sync::Mutex;

use crate::cmds::Args;
use crate::ha::HomeAssistant;
use crate::home::{
    self, change_rows, hazard_token, kind_for, load_map, magic_area, occupant_for, place_entity,
    seed_rows, Place,
};
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, int, or_dict, s, set, slug, text};
use crate::pyjson::{self, lossy, str_of, Value};
use crate::{dumps, dumps_compact, print, token_for, upstream, upstream_url, Ctx};

static EMIT: Mutex<()> = Mutex::new(());

/// `emit(row)`: one compact line, under the lock the source threads share.
pub fn emit(row: &Value) -> Result<(), PyErr> {
    let _guard = EMIT.lock().unwrap_or_else(|p| p.into_inner());
    print(&dumps_compact(row))
}

fn subjects_len(home: &Value) -> i64 {
    match home.get("subjects") {
        Some(Value::Dict(items)) => items.len() as i64,
        _ => 0,
    }
}

fn hello(
    home: &Value,
    source: Value,
    sources: Option<&[Value]>,
    upstream: &str,
    reconnect: bool,
) -> Value {
    let mut row = dict(vec![
        ("type", s("hello")),
        ("adapter", s("homectl")),
        ("source", source),
    ]);
    if let Some(list) = sources {
        set(&mut row, "sources", Value::List(list.to_vec()));
    }
    set(&mut row, "contract", int(1));
    set(&mut row, "upstream", s(upstream));
    set(&mut row, "subjects", int(subjects_len(home)));
    set(&mut row, "reconnect", Value::Bool(reconnect));
    row
}

fn replay(home: &Value, path: &str) -> Result<(), PyErr> {
    let bytes = crate::guard::read_regular_bounded(path, crate::guard::MAX_FILE_BYTES)
        .map_err(|e| crate::net::file_err(&e, path))?;
    let decoded = pyjson::decode_utf8(&bytes).map_err(|m| PyErr::new("UnicodeDecodeError", m))?;
    let text_cp = pyjson::universal_newlines(&decoded);
    let mut start = 0;
    let mut lines: Vec<&[u32]> = Vec::new();
    for (i, &c) in text_cp.iter().enumerate() {
        if c == 0x0A {
            lines.push(&text_cp[start..=i]);
            start = i + 1;
        }
    }
    if start < text_cp.len() {
        lines.push(&text_cp[start..]);
    }
    for line in lines {
        let Ok(row) = pyjson::loads(line) else {
            continue;
        };
        let kind = getv(&row, "type")?;
        let is = |w: &str| matches!(&kind, Value::Str(t) if lossy(t) == w);
        if is("connected") {
            let version = getv(&row, "ha_version")?;
            let shown = format!("Home Assistant {}", text(&version));
            let reconnect = getv(&row, "reconnects")?.truthy();
            emit(&hello(home, s("replay"), None, &shown, reconnect))?;
        } else if is("snapshot") {
            let entities = getv(&row, "entities")?;
            let states = if entities.truthy() {
                py::iter(&entities)?
            } else {
                Vec::new()
            };
            for seed in seed_rows(home, &states)? {
                emit(&seed)?;
            }
            emit(&dict(vec![
                ("type", s("ready")),
                ("subjects", int(subjects_len(home))),
            ]))?;
        } else if is("state_changed") && getv(&row, "new")?.truthy() {
            let entity = py::get_or(&row, "entity_id", s(""))?;
            let old = getv(&row, "old")?;
            let new = py::index(&row, "new")?.clone();
            let old = (old != Value::Null).then_some(old);
            if let Some(out) = change_rows(home, &text(&entity), old.as_ref(), &new)? {
                emit(&out)?;
            }
        } else if is("disconnect") {
            let error = py::get_or(&row, "error", s("replay disconnect"))?;
            emit(&dict(vec![("type", s("bye")), ("error", error)]))?;
        }
    }
    Ok(())
}

pub fn cmd_run(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    if let Some(path) = args.str("replay") {
        replay(&home, &home::pure_path(&path))?;
        return Ok(0);
    }
    let url = upstream_url(&home)?;
    let source = py::get_or(&upstream(&home)?, "source", s("ha"))?;
    let mut sources = vec![source.clone()];
    for (key, name) in [("frigate", "frigate"), ("ring", "ring")] {
        let Some(block) = home.get(key).filter(|b| b.truthy()) else {
            continue;
        };
        if !py::get_or(block, "enabled", Value::Bool(true))?.truthy() {
            continue;
        }
        sources.push(s(name));
        let block = block.clone();
        let env = crate::sources::SourceEnv::from_ctx(ctx);
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                if name == "frigate" {
                    crate::sources::frigate_thread(&block, &env);
                } else {
                    crate::sources::ring_thread(&block, &env);
                }
            })
            .map_err(|e| crate::net::os_err(&e))?;
    }
    let mut reconnects: i64 = 0;
    loop {
        let session = (|| -> Result<(), PyErr> {
            let token = token_for(ctx, &home)?;
            let mut ha = HomeAssistant::connect(&url, &token, 30.0)?;
            emit(&hello(
                &home,
                source.clone(),
                Some(&sources),
                &ha.upstream,
                reconnects > 0,
            ))?;
            let states = py::iter(&ha.states()?)?;
            let rows = seed_rows(&home, &states)?;
            for row in &rows {
                emit(row)?;
            }
            emit(&dict(vec![
                ("type", s("ready")),
                ("subjects", int(rows.len() as i64)),
            ]))?;
            ha.subscribe()?;
            loop {
                let (entity, old, new) = ha.next_change()?;
                if let Some(out) = change_rows(&home, &entity, old.as_ref(), &new)? {
                    emit(&out)?;
                }
            }
        })();
        let Err(e) = session else { continue };
        if e.is_permission() {
            emit(&dict(vec![
                ("type", s("bye")),
                ("error", s(&e.msg)),
                ("fatal", Value::Bool(true)),
            ]))?;
            return Ok(3);
        }
        if e.is_oserror() || e.is_connection_error() || e.is_value_error() {
            reconnects += 1;
            emit(&dict(vec![
                ("type", s("bye")),
                ("error", s(&e.named())),
                ("reconnects", int(reconnects)),
            ]))?;
            ctx.clock
                .sleep(60f64.min(2f64.powi(reconnects.min(6) as i32)));
            continue;
        }
        return Err(e);
    }
}

// ---------------------------------------------------------------- init

const INIT_DOMAINS: [&str; 10] = [
    "media_player",
    "climate", // A thermostat is a subject too
    "light",
    "switch",
    "scene",
    "lock",
    "binary_sensor",
    "event",
    "person",
    "device_tracker",
];

fn slug_v(value: &Value) -> String {
    slug(&text(value))
}

/// `propose_subject(entity, friendly, kind, occupant, place)`.
fn propose_subject(
    entity: &str,
    friendly: Option<&Value>,
    kind: &str,
    occupant: Option<&str>,
    place: &Place,
) -> Result<String, PyErr> {
    let Some((_domain, name)) = entity.split_once('.') else {
        return Err(py::value_error(
            "not enough values to unpack (expected 2, got 1)",
        ));
    };
    let friendly_text = friendly.filter(|f| f.truthy()).map(text);
    let words: Vec<String> = slug(friendly_text.as_deref().unwrap_or(name))
        .split('-')
        .map(str::to_string)
        .collect();
    let area = place.area.as_ref().filter(|a| a.truthy());
    let own_name = |place: &Place| -> String {
        match place.original.as_ref().filter(|o| o.truthy()) {
            Some(o) => text(o),
            None => friendly_text.clone().unwrap_or_else(|| name.to_string()),
        }
    };
    let (mut room, rest): (String, Vec<String>) = if let Some(area) = area {
        let room = slug_v(area);
        let room_words: Vec<&str> = room.split('-').collect();
        let rest = slug(&own_name(place))
            .split('-')
            .filter(|w| !room_words.contains(w))
            .map(str::to_string)
            .collect();
        (room.clone(), rest)
    } else if (kind == "switch" || kind == "scene")
        && place.device.as_ref().is_some_and(Value::truthy)
    {
        let room = slug_v(place.device.as_ref().unwrap_or(&Value::Null));
        let room_words: Vec<&str> = room.split('-').collect();
        let rest = slug(&own_name(place))
            .split('-')
            .filter(|w| !room_words.contains(w))
            .map(str::to_string)
            .collect();
        (room.clone(), rest)
    } else {
        let room = words[0].clone();
        let rest = words[1..].iter().filter(|w| **w != room).cloned().collect();
        (room, rest)
    };
    let joined = |fallback: &str| {
        if rest.is_empty() {
            fallback.to_string()
        } else {
            rest.join("-")
        }
    };
    let strip_words = |drop: &[&str]| -> String {
        let kept: Vec<&str> = words
            .iter()
            .map(String::as_str)
            .filter(|w| !drop.contains(w))
            .collect();
        if kept.is_empty() {
            words[0].clone()
        } else {
            kept.join("-")
        }
    };
    Ok(match kind {
        "camera" => {
            let thing = if name.contains("ding") || name.contains("doorbell") {
                "doorbell"
            } else {
                "motion"
            };
            if area.is_none() {
                room = strip_words(&["ding", "motion", "doorbell", "ring"]);
            }
            format!("{room}/{thing}")
        }
        "media_player" => {
            let mut thing = if name.contains("receiver") {
                "receiver"
            } else {
                "player"
            };
            if name.contains("zone2") {
                thing = "receiver-zone2";
            }
            if area.is_none() {
                room = strip_words(&["receiver", "player", "speaker", "zone2"]);
            }
            format!("{room}/{thing}")
        }
        "light" => format!("{room}/{}", joined("light")),
        "switch" => format!("{room}/{}", joined("switch")),
        "scene" => format!("{room}/scene-{}", joined("scene")),
        "climate" => format!("{room}/{}", joined("thermostat")),
        "occupancy" => {
            if let Some(area_name) = magic_area(entity) {
                return Ok(format!("{}/occupancy", slug(&area_name)));
            }
            if area.is_none() {
                room = if words.len() >= 2 && py::isdigit(&words[1]) {
                    words[..2].join("-")
                } else {
                    words[0].clone()
                };
            }
            format!("{room}/{}", occupant.unwrap_or("occupancy"))
        }
        "person" => format!("{}/presence", words[0]),
        _ => format!("{room}/{}", joined("state")),
    })
}

pub(crate) fn propose_map(
    states: &[Value],
    registry: &Value,
    include_settings: bool,
) -> Result<(Value, Value), PyErr> {
    let mut subjects: Vec<(String, Value)> = Vec::new();
    let mut by_kind: Vec<(String, i64)> = Vec::new();
    let (mut placed, mut skipped, mut hazards) = (0i64, 0i64, 0i64);
    for state in states {
        let entity = text(&py::get_or(state, "entity_id", s(""))?);
        let attrs = or_dict(get(state, "attributes")?);
        let device_class = get(&attrs, "device_class")?.cloned();
        let domain = entity.split('.').next().unwrap_or("");
        if !INIT_DOMAINS.contains(&domain) {
            continue;
        }
        let kind = kind_for(&entity, device_class.as_ref());
        if kind == "other" {
            continue;
        }
        let place = place_entity(&entity, registry)?;
        if place.settings && !include_settings {
            skipped += 1;
            continue;
        }
        let mut spec = dict(vec![("entity", s(&entity)), ("kind", s(kind))]);
        let mut occupant = None;
        if kind == "occupancy" {
            let o = occupant_for(&entity, device_class.as_ref());
            occupant = Some(o);
            set(&mut spec, "occupant", s(o));
        }
        let friendly = get(&attrs, "friendly_name")?.cloned();
        if let Some(f) = friendly.as_ref().filter(|f| f.truthy()) {
            set(&mut spec, "label", f.clone());
        }
        let mut subject = propose_subject(&entity, friendly.as_ref(), kind, occupant, &place)?;
        while subjects.iter().any(|(k, _)| *k == subject) {
            subject.push_str("-2");
        }
        if kind == "switch" {
            let entity_v = s(&entity);
            if let Some(token) =
                hazard_token(&[Some(&entity_v), friendly.as_ref(), place.original.as_ref()])
            {
                set(&mut spec, "tier", s("confirm"));
                set(&mut spec, "hazard", s(&token));
                hazards += 1;
            }
        }
        let room = subject.split('/').next().unwrap_or("").to_string();
        if place.area.as_ref().is_some_and(Value::truthy) {
            placed += 1;
            set(&mut spec, "room", s(&room));
        } else if matches!(
            kind,
            "media_player" | "light" | "switch" | "scene" | "climate"
        ) || magic_area(&entity).is_some()
        {
            set(&mut spec, "room", s(&room));
        }
        subjects.push((subject, spec));
        match by_kind.iter_mut().find(|(k, _)| k == kind) {
            Some(slot) => slot.1 += 1,
            None => by_kind.push((kind.to_string(), 1)),
        }
    }
    by_kind.sort();
    let count = subjects.len() as i64;
    subjects.sort_by(|a, b| a.0.cmp(&b.0));
    let proposal = dict(vec![
        ("subjects", int(count)),
        (
            "by_kind",
            Value::Dict(
                by_kind
                    .into_iter()
                    .map(|(k, n)| (str_of(&k), int(n)))
                    .collect(),
            ),
        ),
        ("placed", int(placed)),
        ("skipped_settings", int(skipped)),
        ("hazard_confirm", int(hazards)),
    ]);
    Ok((
        Value::Dict(subjects.into_iter().map(|(k, v)| (str_of(&k), v)).collect()),
        proposal,
    ))
}

fn propose_zones(subjects: &Value, registry: &Value) -> Result<Value, PyErr> {
    let floors = or_dict(get(registry, "floors")?);
    let area_floors = or_dict(get(registry, "area_floors")?);
    if !floors.truthy() || !area_floors.truthy() {
        return Ok(Value::Dict(Vec::new()));
    }
    let entities = or_dict(get(registry, "entities")?);
    let devices = or_dict(get(registry, "devices")?);
    let mut rooms_by_floor: Vec<(String, Vec<String>)> = Vec::new();
    for (subject, spec) in py::items(subjects)? {
        let subject = lossy(&subject);
        let entity = text(&py::get_or(&spec, "entity", s(""))?);
        let row = or_dict(get(&entities, &entity)?);
        let device_key = match get(&row, "device_id")? {
            Some(v) if v.truthy() => text(v),
            _ => String::new(),
        };
        let device = or_dict(get(&devices, &device_key)?);
        let area_id = match get(&row, "area_id")? {
            Some(v) if v.truthy() => Some(v.clone()),
            _ => get(&device, "area_id")?.cloned().filter(Value::truthy),
        };
        let Some(area_id) = area_id else { continue };
        let Some(floor_id) = get(&area_floors, &text(&area_id))?.cloned() else {
            continue;
        };
        let floor_key = text(&floor_id);
        if floors.get(&floor_key).is_none() {
            continue;
        }
        let room = subject.split('/').next().unwrap_or("").to_string();
        match rooms_by_floor.iter_mut().find(|(k, _)| *k == floor_key) {
            Some(slot) => {
                if !slot.1.contains(&room) {
                    slot.1.push(room);
                }
            }
            None => rooms_by_floor.push((floor_key, vec![room])),
        }
    }
    rooms_by_floor.sort_by(|a, b| a.0.cmp(&b.0));
    let mut zones: Vec<(Vec<u32>, Value)> = Vec::new();
    for (floor_id, mut rooms) in rooms_by_floor {
        let floor = floors.get(&floor_id).cloned().unwrap_or(Value::Null);
        let name = match get(&floor, "name")? {
            Some(n) if n.truthy() => slug_v(n),
            _ => slug(&floor_id),
        };
        let raw_aliases = getv(&floor, "aliases")?;
        let mut aliases: Vec<String> = Vec::new();
        if raw_aliases.truthy() {
            for a in py::iter(&raw_aliases)? {
                let t = py::lower(&py::strip(&text(&a)));
                if !t.is_empty() && !aliases.contains(&t) {
                    aliases.push(t);
                }
            }
        }
        aliases.sort();
        rooms.sort();
        let value = if aliases.is_empty() {
            py::list_s(&rooms)
        } else {
            dict(vec![
                ("rooms", py::list_s(&rooms)),
                ("aliases", py::list_s(&aliases)),
            ])
        };
        let key = str_of(&name);
        match zones.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => zones.push((key, value)),
        }
    }
    Ok(Value::Dict(zones))
}

/// `json.dumps(value, indent=2, ensure_ascii=False)`.
fn dumps_unicode(value: &Value, level: usize, out: &mut String) {
    let pad = |n: usize| " ".repeat(2 * n);
    match value {
        Value::Str(t) => {
            out.push('"');
            for &c in t {
                match c {
                    0x22 => out.push_str("\\\""),
                    0x5C => out.push_str("\\\\"),
                    0x0A => out.push_str("\\n"),
                    0x0D => out.push_str("\\r"),
                    0x09 => out.push_str("\\t"),
                    0x08 => out.push_str("\\b"),
                    0x0C => out.push_str("\\f"),
                    0x00..=0x1F => out.push_str(&format!("\\u{c:04x}")),
                    _ => out.push(char::from_u32(c).unwrap_or('\u{fffd}')),
                }
            }
            out.push('"');
        }
        Value::List(items) if items.is_empty() => out.push_str("[]"),
        Value::Dict(items) if items.is_empty() => out.push_str("{}"),
        Value::List(items) => {
            out.push('[');
            for (k, item) in items.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&pad(level + 1));
                dumps_unicode(item, level + 1, out);
            }
            out.push('\n');
            out.push_str(&pad(level));
            out.push(']');
        }
        Value::Dict(items) => {
            out.push('{');
            for (k, (key, item)) in items.iter().enumerate() {
                if k > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&pad(level + 1));
                dumps_unicode(&Value::Str(key.clone()), level + 1, out);
                out.push_str(": ");
                dumps_unicode(item, level + 1, out);
            }
            out.push('\n');
            out.push_str(&pad(level));
            out.push('}');
        }
        scalar => out.push_str(&dumps(scalar, None)),
    }
}

pub fn cmd_init(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let path = args.map.clone();
    if std::fs::metadata(&path).is_ok() && !args.flag("force") {
        print(&dumps(
            &dict(vec![
                ("ok", Value::Bool(false)),
                (
                    "error",
                    s(&format!("{path} exists (use --force to overwrite)")),
                ),
            ]),
            None,
        ))?;
        return Ok(2);
    }
    let url = args
        .str("url")
        .unwrap_or_else(|| crate::DEFAULT_URL.to_string());
    let token_file = args
        .str("token_file")
        .unwrap_or_else(|| ctx.token_file.clone());
    let mut home = dict(vec![
        (
            "upstream",
            dict(vec![
                ("source", s("ha")),
                ("url", s(&url)),
                ("token_file", s(&token_file)),
            ]),
        ),
        ("subjects", Value::Dict(Vec::new())),
    ]);
    let token = token_for(ctx, &home)?;
    let mut ha = HomeAssistant::connect(&url, &token, 30.0)?;
    let states = py::iter(&ha.states()?)?;
    let registry = match ha.registry() {
        Ok(r) => r,
        Err(e)
            if e.is_connection_error()
                || e.is_oserror()
                || e.name == "KeyError"
                || e.is_value_error() =>
        {
            print(&dumps(
                &dict(vec![
                    ("type", s("status")),
                    ("registry", s(&format!("unavailable: {}", e.msg))),
                ]),
                None,
            ))?;
            Value::Dict(Vec::new())
        }
        Err(e) => return Err(e),
    };
    let (subjects, mut proposal) = propose_map(&states, &registry, args.flag("include_settings"))?;
    let zones = propose_zones(&subjects, &registry)?;
    set(&mut home, "subjects", subjects);
    if let Value::Dict(z) = &zones {
        if !z.is_empty() {
            let n = z.len() as i64;
            set(&mut home, "zones", zones.clone());
            set(&mut proposal, "zones", int(n));
        }
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| crate::net::file_err(&e, &parent.to_string_lossy()))?;
        }
    }
    let mut body = String::new();
    dumps_unicode(&home, 0, &mut body);
    body.push('\n');
    std::fs::write(&path, body).map_err(|e| crate::net::file_err(&e, &path))?;
    let mut out = dict(vec![
        ("ok", Value::Bool(true)),
        ("map", s(&path)),
        ("upstream", s(&ha.upstream)),
    ]);
    for (k, v) in py::items(&proposal)? {
        set(&mut out, &lossy(&k), v);
    }
    print(&dumps(&out, None))?;
    Ok(0)
}
