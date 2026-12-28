//! The command line (argparse, its 3.9 text and exit codes) and the commands that are not the events-in
//! loop or the recap: `act`, `undo`, `restore`, `list`, `subjects`, `aliases`, `probe`, `init`, `notify`,
//! `notify-services`.

use crate::act::Policy;
use crate::argparse::{Kind, Namespace, Opt, Parser};
use crate::group;
use crate::ha::{HomeAssistant, Rest};
use crate::help;
use crate::home::{self, by_entity, kind_of, load_map, subjects, verbs_of, with_name};
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, int, s, set, text};
use crate::pyjson::{self, lossy, str_of, Value};
use crate::resolve::rooms_in;
use crate::{dumps, print, token_for, upstream, upstream_url, Ctx};

/// `act`, beside this file.
#[path = "cmds_act.rs"]
mod act_cmd;

const fn opt(names: &'static [&'static str], kind: Kind, dest: &'static str) -> Opt {
    Opt {
        names,
        kind,
        dest,
        required: false,
    }
}

const fn req(names: &'static [&'static str], dest: &'static str) -> Opt {
    Opt {
        names,
        kind: Kind::Store,
        dest,
        required: true,
    }
}

const POLICY_OPTS: [Opt; 4] = [
    opt(&["--allow-kinds"], Kind::Store, "allow_kinds"),
    opt(&["--confirm-subjects"], Kind::Store, "confirm_subjects"),
    opt(&["--settle-s"], Kind::StoreFloat, "settle_s"),
    opt(&["--owner"], Kind::Store, "owner"),
];

const INIT: Parser = Parser {
    prog: "homectl init",
    usage: help::INIT_USAGE,
    help: help::INIT_HELP,
    opts: &[
        opt(&["--url"], Kind::Store, "url"),
        opt(&["--token-file"], Kind::Store, "token_file"),
        opt(&["--force"], Kind::StoreTrue, "force"),
        opt(&["--include-settings"], Kind::StoreTrue, "include_settings"),
    ],
    commands: &[],
};
const LIST: Parser = Parser {
    prog: "homectl list",
    usage: help::LIST_USAGE,
    help: help::LIST_HELP,
    opts: &[opt(&["--compact"], Kind::StoreTrue, "compact")],
    commands: &[],
};
const PROBE: Parser = Parser {
    prog: "homectl probe",
    usage: help::PROBE_USAGE,
    help: help::PROBE_HELP,
    opts: &[],
    commands: &[],
};
const SUBJECTS: Parser = Parser {
    prog: "homectl subjects",
    usage: help::SUBJECTS_USAGE,
    help: help::SUBJECTS_HELP,
    opts: &[
        opt(&["--compact"], Kind::StoreTrue, "compact"),
        opt(&["--no-exposed"], Kind::StoreTrue, "no_exposed"),
    ],
    commands: &[],
};
const ALIASES: Parser = Parser {
    prog: "homectl aliases",
    usage: help::ALIASES_USAGE,
    help: help::ALIASES_HELP,
    opts: &[opt(&["--write"], Kind::StoreTrue, "write")],
    commands: &[],
};
const RECAP: Parser = Parser {
    prog: "homectl recap",
    usage: help::RECAP_USAGE,
    help: help::RECAP_HELP,
    opts: &[
        opt(&["--since"], Kind::Store, "since"),
        opt(&["--until"], Kind::Store, "until"),
        opt(&["--limit"], Kind::StoreInt, "limit"),
        opt(&["--per-subject"], Kind::StoreInt, "per_subject"),
        opt(&["--compact"], Kind::StoreTrue, "compact"),
    ],
    commands: &[],
};
const RUN: Parser = Parser {
    prog: "homectl run",
    usage: help::RUN_USAGE,
    help: help::RUN_HELP,
    opts: &[opt(&["--replay"], Kind::Store, "replay")],
    commands: &[],
};
const ACT: Parser = Parser {
    prog: "homectl act",
    usage: help::ACT_USAGE,
    help: help::ACT_HELP,
    opts: &[
        req(&["--subject"], "subject"),
        req(&["--verb"], "verb"),
        opt(&["--value"], Kind::StoreFloat, "value"),
        opt(&["--query"], Kind::Store, "query"),
        POLICY_OPTS[0],
        POLICY_OPTS[1],
        POLICY_OPTS[2],
        POLICY_OPTS[3],
        opt(&["--room"], Kind::Store, "room"),
        opt(&["--confirmed"], Kind::StoreTrue, "confirmed"),
        opt(&["--confirm-code"], Kind::Store, "confirm_code"),
    ],
    commands: &[],
};
const UNDO: Parser = Parser {
    prog: "homectl undo",
    usage: help::UNDO_USAGE,
    help: help::UNDO_HELP,
    opts: &[
        opt(&["--label"], Kind::Store, "label"),
        POLICY_OPTS[0],
        POLICY_OPTS[1],
        POLICY_OPTS[2],
        POLICY_OPTS[3],
    ],
    commands: &[],
};
const RESTORE: Parser = Parser {
    prog: "homectl restore",
    usage: help::RESTORE_USAGE,
    help: help::RESTORE_HELP,
    opts: &[
        req(&["--subject"], "subject"),
        POLICY_OPTS[0],
        POLICY_OPTS[1],
        POLICY_OPTS[2],
        POLICY_OPTS[3],
        opt(&["--room"], Kind::Store, "room"),
    ],
    commands: &[],
};
const NOTIFY: Parser = Parser {
    prog: "homectl notify",
    usage: help::NOTIFY_USAGE,
    help: help::NOTIFY_HELP,
    opts: &[],
    commands: &[],
};
const NOTIFY_SERVICES: Parser = Parser {
    prog: "homectl notify-services",
    usage: help::NOTIFY_SERVICES_USAGE,
    help: help::NOTIFY_SERVICES_HELP,
    opts: &[],
    commands: &[],
};
/// The Admin's refresh for the Ring devices ([`crate::sources::ring_snapshot`]).
const RING_SNAPSHOT: Parser = Parser {
    prog: "homectl ring-snapshot",
    usage: help::RING_SNAPSHOT_USAGE,
    help: help::RING_SNAPSHOT_HELP,
    opts: &[
        opt(&["--subjects"], Kind::Store, "subjects"),
        opt(&["--wait"], Kind::StoreFloat, "wait"),
    ],
    commands: &[],
};
/// One PTZ camera's nudge, zoom step, preset or recenter ([`crate::sources::camera_ptz`]).
const CAMERA_PTZ: Parser = Parser {
    prog: "homectl camera-ptz",
    usage: help::CAMERA_PTZ_USAGE,
    help: help::CAMERA_PTZ_HELP,
    opts: &[
        opt(&["--subject"], Kind::Store, "subject"),
        opt(
            &["--move"],
            Kind::Choice(&["up", "down", "left", "right"]),
            "move",
        ),
        opt(&["--zoom"], Kind::Choice(&["in", "out"]), "zoom"),
        opt(&["--seconds"], Kind::StoreFloat, "seconds"),
        opt(&["--preset"], Kind::Store, "preset"),
        opt(&["--home"], Kind::StoreTrue, "home"),
    ],
    commands: &[],
};
const TOP: Parser = Parser {
    prog: "homectl",
    usage: help::TOP_USAGE,
    help: help::TOP_HELP,
    opts: &[opt(&["--map"], Kind::Store, "map")],
    commands: &[
        ("init", &INIT),
        ("list", &LIST),
        ("probe", &PROBE),
        ("subjects", &SUBJECTS),
        ("aliases", &ALIASES),
        ("recap", &RECAP),
        ("run", &RUN),
        ("act", &ACT),
        ("undo", &UNDO),
        ("restore", &RESTORE),
        ("notify", &NOTIFY),
        ("notify-services", &NOTIFY_SERVICES),
        ("ring-snapshot", &RING_SNAPSHOT),
        ("camera-ptz", &CAMERA_PTZ),
    ],
};

/// The parsed command line with homectl's defaults applied.
pub struct Args {
    pub ns: Namespace,
    pub map: String,
}

impl Args {
    pub fn str(&self, dest: &str) -> Option<String> {
        self.ns.str(dest).map(str::to_string)
    }

    pub fn flag(&self, dest: &str) -> bool {
        self.ns.flag(dest)
    }

    fn policy(&self) -> Policy {
        let allow = self
            .str("allow_kinds")
            .unwrap_or_else(|| "light,switch,scene,media_player".to_string());
        let confirm = self.str("confirm_subjects").unwrap_or_default();
        Policy {
            allow_kinds: allow
                .split(',')
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect(),
            confirm_subjects: confirm
                .split(',')
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect(),
            settle_s: self.ns.float("settle_s").unwrap_or(3.0),
            owner: self.str("owner"),
        }
    }
}

/// `main(argv)`.
pub fn dispatch(ctx: &mut Ctx, argv: &[String]) -> Result<i32, PyErr> {
    let ns = match TOP.parse(argv) {
        Ok(ns) => ns,
        Err(exit) => {
            print!("{}", exit.stdout);
            eprint!("{}", exit.stderr);
            return Ok(exit.code);
        }
    };
    let map = home::pure_path(
        &ns.str("map")
            .map_or_else(|| ctx.map_file.clone(), str::to_string),
    );
    let args = Args { ns, map };
    match args.ns.command.unwrap_or("") {
        "init" => cmd_init(ctx, &args),
        "list" => cmd_list(ctx, &args),
        "probe" => cmd_probe(ctx, &args),
        "subjects" => cmd_subjects(ctx, &args),
        "aliases" => cmd_aliases(ctx, &args),
        "recap" => crate::recap::cmd_recap(ctx, &args),
        "run" => crate::run::cmd_run(ctx, &args),
        "act" => act_cmd::cmd_act(ctx, &args),
        "undo" => cmd_undo(ctx, &args),
        "restore" => cmd_restore(ctx, &args),
        "notify" => cmd_notify(ctx, &args),
        "ring-snapshot" => crate::sources::ring_snapshot::cmd(ctx, &args),
        "camera-ptz" => crate::sources::camera_ptz::cmd(ctx, &args),
        _ => cmd_notify_services(ctx, &args),
    }
}

/// `print_receipt(receipt)`: one line under `HOMECTL_COMPACT`, indented otherwise.
pub(crate) fn print_receipt(ctx: &Ctx, receipt: &Value) -> Result<(), PyErr> {
    let compact = ctx.env("HOMECTL_COMPACT").is_some_and(|v| !v.is_empty());
    if compact {
        print(&crate::dumps_compact(receipt))
    } else {
        print(&dumps(receipt, Some(1)))
    }
}

/// `json.load(sys.stdin)` as UTF-8 with surrogateescape: the value, or the
/// error text of the JSONDecodeError.
fn read_stdin_json() -> Result<Result<Value, String>, PyErr> {
    use std::io::Read;
    let mut raw = Vec::new();
    std::io::stdin()
        .take((crate::guard::MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|e| crate::net::os_err(&e))?;
    if raw.len() > crate::guard::MAX_FILE_BYTES {
        return Ok(Err("stdin exceeds maximum size".to_string()));
    }
    let text = decode_surrogateescape(&raw);
    let text = pyjson::universal_newlines(&text);
    match pyjson::loads(&text) {
        Ok(v) => Ok(Ok(v)),
        Err(msg) if msg.starts_with("maximum recursion") => Err(PyErr::new("RecursionError", msg)),
        Err(msg) => Ok(Err(msg)),
    }
}

/// UTF-8 with `surrogateescape`: an undecodable byte becomes U+DC80 + byte.
pub fn decode_surrogateescape(mut bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(bytes.len());
    while !bytes.is_empty() {
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                out.extend(text.chars().map(u32::from));
                break;
            }
            Err(e) => {
                let (good, bad) = bytes.split_at(e.valid_up_to());
                out.extend(
                    std::str::from_utf8(good)
                        .unwrap_or("")
                        .chars()
                        .map(u32::from),
                );
                let skip = e.error_len().unwrap_or(bad.len());
                out.extend(bad[..skip].iter().map(|&b| 0xDC00 + u32::from(b)));
                bytes = &bad[skip..];
            }
        }
    }
    out
}

fn bad_plan(error: &str) -> Result<(), PyErr> {
    print(&dumps(
        &dict(vec![
            ("ok", Value::Bool(false)),
            ("reason", s("bad_plan")),
            ("error", s(error)),
        ]),
        None,
    ))
}

fn cmd_undo(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let policy = args.policy();
    let plan = match read_stdin_json()? {
        Ok(v) => v,
        Err(msg) => {
            bad_plan(&msg)?;
            return Ok(2);
        }
    };
    let steps = match &plan {
        Value::List(items) if !items.is_empty() => items.clone(),
        _ => {
            bad_plan("expected a non-empty list")?;
            return Ok(2);
        }
    };
    let label = args
        .str("label")
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "that".to_string());
    let (receipt, code) = group::undo_plan(ctx, &home, &label, &steps, &policy)?;
    print_receipt(ctx, &receipt)?;
    Ok(code)
}

fn cmd_restore(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let policy = args.policy();
    let remembered = match read_stdin_json()? {
        Ok(v) => v,
        Err(msg) => {
            bad_plan(&msg)?;
            return Ok(2);
        }
    };
    let Value::List(steps) = remembered else {
        bad_plan("expected a list")?;
        return Ok(2);
    };
    let subject = args.str("subject").unwrap_or_default();
    let room = args.str("room");
    let (receipt, code) = group::restore(ctx, &home, &subject, &steps, &policy, room.as_deref())?;
    print_receipt(ctx, &receipt)?;
    Ok(code)
}

fn source_of(home: &Value) -> Result<Value, PyErr> {
    py::get_or(&upstream(home)?, "source", s("ha"))
}

fn indent_of(args: &Args) -> Option<usize> {
    (!args.flag("compact")).then_some(1)
}

fn cmd_list(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let mut rows = Vec::new();
    for (subject, spec) in subjects(&home) {
        let mut row = dict(vec![("subject", s(&subject))]);
        for (k, v) in py::items(&spec)? {
            set(&mut row, &lossy(&k), v);
        }
        rows.push(row);
    }
    let mut out = dict(vec![
        ("ok", Value::Bool(true)),
        ("source", source_of(&home)?),
        ("subjects", Value::List(rows)),
    ]);
    if let Some(frigate) = home.get("frigate").filter(|f| f.truthy()) {
        let cameras = py::get_or(frigate, "cameras", Value::Dict(Vec::new()))?;
        set(
            &mut out,
            "frigate",
            dict(vec![
                ("cameras", cameras),
                (
                    "topics",
                    py::list_s(&["frigate/events", "frigate/reviews", "frigate/stats"]),
                ),
            ]),
        );
    }
    crate::camera_map::attach_duplicate_numbers(&home, &mut out)?;
    print(&dumps(&out, indent_of(args)))?;
    Ok(0)
}

fn unreachable_row(e: &PyErr) -> Value {
    dict(vec![
        ("ok", Value::Bool(false)),
        ("error", s(&e.named())),
        ("reason", s("upstream_unreachable")),
    ])
}

fn refused_row(e: &PyErr) -> Value {
    dict(vec![
        ("ok", Value::Bool(false)),
        ("error", s(&e.msg)),
        ("reason", s("upstream_refused")),
    ])
}

/// `re.match(r"\d{4}-\d{2}-\d{2}T", text)`.
pub fn iso_time_prefix(text: &str) -> bool {
    let c: Vec<char> = text.chars().take(11).collect();
    if c.len() < 11 {
        return false;
    }
    let d = |i: usize| py::is_digit_re(c[i]);
    d(0) && d(1)
        && d(2)
        && d(3)
        && c[4] == '-'
        && d(5)
        && d(6)
        && c[7] == '-'
        && d(8)
        && d(9)
        && c[10] == 'T'
}

fn subject_rows(
    home: &Value,
    states: &[Value],
    exposed: Option<&[(String, bool)]>,
) -> Result<Value, PyErr> {
    let mut by_id: Vec<(String, Value)> = Vec::new();
    for st in states {
        if !matches!(st, Value::Dict(_)) {
            continue;
        }
        let id = getv(st, "entity_id")?;
        if !id.truthy() {
            continue;
        }
        let key = text(&id);
        match by_id.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = st.clone(),
            None => by_id.push((key, st.clone())),
        }
    }
    let mut rows: Vec<(String, Value)> = Vec::new();
    for (subject, spec) in subjects(home) {
        let kind = kind_of(&spec)?;
        if verbs_of(&kind).is_empty() {
            continue;
        }
        let entity_v = py::get_or(&spec, "entity", s(""))?;
        let entity = text(&entity_v);
        let room = match get(&spec, "room")? {
            Some(r) if r.truthy() => r.clone(),
            _ => match subject.split_once('/') {
                Some((room, _)) => s(room),
                None => Value::Null,
            },
        };
        let raw = by_id
            .iter()
            .find(|(k, _)| *k == entity)
            .map(|(_, v)| v.clone());
        let raw_truthy = raw.as_ref().filter(|r| r.truthy());
        let mut state = match raw_truthy {
            Some(r) => crate::act::summarize_state(&kind, Some(r))?,
            None => dict(vec![("state", s("missing"))]),
        };
        if kind == "scene" && raw_truthy.is_some() {
            let st = text(state.get("state").unwrap_or(&Value::Null));
            if iso_time_prefix(&st) {
                state = dict(vec![("state", s("activated")), ("last_activated", s(&st))]);
            }
        }
        let mut row = dict(vec![
            ("subject", s(&subject)),
            ("entity", entity_v.clone()),
            ("kind", py::get_or(&spec, "kind", s("other"))?),
            ("room", room),
            ("label", getv(&spec, "label")?),
            ("state", state),
            (
                "verbs",
                py::list_s(&home::subject_verbs(home, &kind, raw.as_ref())?),
            ),
        ]);
        if let Some(table) = exposed {
            let on = table.iter().any(|(e, flag)| *e == entity && *flag);
            set(&mut row, "exposed", Value::Bool(on));
        }
        rows.push((subject, row));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let total = rows.len();
    let missing: Vec<String> = {
        let mut m: Vec<String> = rows
            .iter()
            .filter(|(_, r)| {
                matches!(r.get("state").and_then(|st| st.get("state")), Some(Value::Str(t)) if lossy(t) == "missing")
            })
            .map(|(sub, _)| sub.clone())
            .collect();
        m.sort();
        m
    };
    Ok(dict(vec![
        ("ok", Value::Bool(true)),
        ("source", source_of(home)?),
        ("rooms", py::list_s(&rooms_in(home))),
        (
            "subjects",
            Value::List(rows.iter().take(150).map(|(_, r)| r.clone()).collect()),
        ),
        ("total", int(total as i64)),
        ("truncated", Value::Bool(total > 150)),
        ("missing_upstream", py::list_s(&missing)),
    ]))
}

fn cmd_subjects(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let url = upstream_url(&home)?;
    let fetched = token_for(ctx, &home).and_then(|token| {
        let states = Rest::new(&url, &token).states()?;
        Ok((token, states))
    });
    let (token, states) = match fetched {
        Ok(v) => v,
        Err(e) if e.is_permission() => {
            print(&dumps(&refused_row(&e), None))?;
            return Ok(3);
        }
        Err(e) if e.is_oserror() || e.is_connection_error() || e.is_value_error() => {
            print(&dumps(&unreachable_row(&e), None))?;
            return Ok(3);
        }
        Err(e) => return Err(e),
    };
    let mut exposed: Option<Vec<(String, bool)>> = None;
    let mut exposed_error: Option<String> = None;
    if !args.flag("no_exposed") {
        match HomeAssistant::connect(&url, &token, 10.0).and_then(|mut ha| ha.exposed()) {
            Ok(table) => exposed = Some(table),
            Err(e) if e.is_oserror() || e.is_connection_error() || e.is_value_error() => {
                exposed_error = Some(e.named());
            }
            Err(e) => return Err(e),
        }
    }
    let mut out = subject_rows(&home, &states, exposed.as_deref())?;
    if let Some(err) = exposed_error {
        set(&mut out, "exposed_error", s(&err));
    }
    let missing = out.get("missing_upstream").is_some_and(Value::truthy);
    crate::camera_map::attach_duplicate_numbers(&home, &mut out)?;
    print(&dumps(&out, indent_of(args)))?;
    Ok(if missing { 1 } else { 0 })
}

fn alias_table(home: &Value, entries: &Value, exposed: &[(String, bool)]) -> Result<Value, PyErr> {
    let mut owned = by_entity(home);
    owned.sort_by(|a, b| a.0.cmp(&b.0));
    let mut owners: Vec<(String, Vec<String>)> = Vec::new();
    let mut unexposed: Vec<String> = Vec::new();
    for (entity, (subject, _spec)) in owned {
        let entry = py::or_dict(get(entries, &entity)?);
        let raw = getv(&entry, "aliases")?;
        let raw = if raw.truthy() {
            py::iter(&raw)?
        } else {
            Vec::new()
        };
        let names: Vec<String> = raw
            .iter()
            .filter_map(|n| match n {
                Value::Str(t) if !py::strip(&lossy(t)).is_empty() => {
                    Some(home::alias_key(&lossy(t)))
                }
                _ => None,
            })
            .filter(|n| !n.is_empty())
            .collect();
        if names.is_empty() {
            continue;
        }
        if !exposed.iter().any(|(e, on)| *e == entity && *on) {
            unexposed.push(subject);
            continue;
        }
        for name in names {
            match owners.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => {
                    if !slot.1.contains(&subject) {
                        slot.1.push(subject.clone());
                    }
                }
                None => owners.push((name, vec![subject.clone()])),
            }
        }
    }
    owners.sort_by(|a, b| a.0.cmp(&b.0));
    let conflicts: Vec<String> = owners
        .iter()
        .filter(|(_, subs)| subs.len() > 1)
        .map(|(n, _)| n.clone())
        .collect();
    let mut aliases: Vec<(String, Vec<String>)> = Vec::new();
    for (name, subs) in &owners {
        if subs.len() == 1 {
            match aliases.iter_mut().find(|(sub, _)| *sub == subs[0]) {
                Some(slot) => slot.1.push(name.clone()),
                None => aliases.push((subs[0].clone(), vec![name.clone()])),
            }
        }
    }
    unexposed.sort();
    Ok(dict(vec![
        (
            "aliases",
            Value::Dict(
                aliases
                    .into_iter()
                    .map(|(sub, names)| (str_of(&sub), py::list_s(&names)))
                    .collect(),
            ),
        ),
        ("conflicts", py::list_s(&conflicts)),
        ("unexposed", py::list_s(&unexposed)),
    ]))
}

fn cmd_aliases(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let url = upstream_url(&home)?;
    let read = (|| -> Result<(Value, Vec<(String, bool)>), PyErr> {
        let token = token_for(ctx, &home)?;
        let mut ha = HomeAssistant::connect(&url, &token, 15.0)?;
        let mut entities: Vec<String> = by_entity(&home).into_iter().map(|(e, _)| e).collect();
        entities.sort();
        let entries = ha.result_or_raise(vec![
            ("type", s("config/entity_registry/get_entries")),
            ("entity_ids", py::list_s(&entities)),
        ])?;
        let exposed = ha.exposed()?;
        Ok((entries, exposed))
    })();
    let (entries, exposed) = match read {
        Ok(v) => v,
        Err(e) if e.is_permission() => {
            print(&dumps(&refused_row(&e), None))?;
            return Ok(3);
        }
        Err(e) if e.is_oserror() || e.is_connection_error() || e.is_value_error() => {
            print(&dumps(&unreachable_row(&e), None))?;
            return Ok(3);
        }
        Err(e) => return Err(e),
    };
    let entries = if matches!(entries, Value::Dict(_)) {
        entries
    } else {
        Value::Dict(Vec::new())
    };
    let table = alias_table(&home, &entries, &exposed)?;
    let mut out = dict(vec![("ok", Value::Bool(true))]);
    for (k, v) in py::items(&table)? {
        set(&mut out, &lossy(&k), v);
    }
    if args.flag("write") {
        let target = with_name(&args.map, home::ALIAS_FILE_NAME);
        let tmp = match target.rfind('.') {
            Some(dot) if dot > target.rfind('/').map_or(0, |i| i + 1) => {
                format!("{}.tmp", &target[..dot])
            }
            _ => format!("{target}.tmp"),
        };
        let mut written = dict(vec![(
            "written_at",
            s(&ctx.clock.utcnow()?.isoformat(false)),
        )]);
        for (k, v) in py::items(&table)? {
            set(&mut written, &lossy(&k), v);
        }
        std::fs::write(&tmp, format!("{}\n", dumps(&written, Some(1))))
            .map_err(|e| crate::net::file_err(&e, &tmp))?;
        std::fs::rename(&tmp, &target).map_err(|e| crate::net::file_err(&e, &tmp))?;
        set(&mut out, "written", s(&target));
    }
    print(&dumps(&out, Some(1)))?;
    Ok(0)
}

fn cmd_probe(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let url = upstream_url(&home)?;
    let connected =
        token_for(ctx, &home).and_then(|token| HomeAssistant::connect(&url, &token, 10.0));
    let mut ha = match connected {
        Ok(ha) => ha,
        Err(e) if e.is_permission() => {
            print(&dumps(
                &dict(vec![("ok", Value::Bool(false)), ("error", s(&e.msg))]),
                None,
            ))?;
            return Ok(3);
        }
        Err(e) if e.is_oserror() || e.is_connection_error() => {
            print(&dumps(
                &dict(vec![("ok", Value::Bool(false)), ("error", s(&e.named()))]),
                None,
            ))?;
            return Ok(3);
        }
        Err(e) => return Err(e),
    };
    let mut present: Vec<Value> = Vec::new();
    for st in py::iter(&ha.states()?)? {
        present.push(getv(&st, "entity_id")?);
    }
    let mapped = by_entity(&home);
    let mut missing: Vec<String> = mapped
        .iter()
        .filter(|(e, _)| !present.iter().any(|p| py::py_eq(p, &s(e))))
        .map(|(e, _)| e.clone())
        .collect();
    missing.sort();
    let ok = missing.is_empty();
    print(&dumps(
        &dict(vec![
            ("ok", Value::Bool(ok)),
            ("upstream", s(&ha.upstream)),
            ("subjects", int(mapped.len() as i64)),
            ("missing_upstream", py::list_s(&missing)),
        ]),
        None,
    ))?;
    Ok(if ok { 0 } else { 1 })
}

fn cmd_init(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    crate::run::cmd_init(ctx, args)
}

// ---------------------------------------------------------------- notify

fn notify_service_ok(name: &str) -> bool {
    let n = name.chars().count();
    (1..=80).contains(&n)
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn notify_payload(request: &Value) -> Result<(String, Value), &'static str> {
    let Value::Dict(items) = request else {
        return Err("bad_request");
    };
    let allowed = ["service", "title", "message", "urgent"];
    if items
        .iter()
        .any(|(k, _)| !allowed.contains(&lossy(k).as_str()))
    {
        return Err("bad_request");
    }
    let service = match request.get("service") {
        Some(Value::Str(t)) if notify_service_ok(&lossy(t)) => lossy(t),
        _ => return Err("bad_service"),
    };
    let message = match request.get("message") {
        Some(Value::Str(t)) if !py::strip(&lossy(t)).is_empty() && t.len() <= 200 => lossy(t),
        _ => return Err("bad_message"),
    };
    let title = match request.get("title") {
        None => "Vulpine".to_string(),
        Some(Value::Str(t)) if !py::strip(&lossy(t)).is_empty() && t.len() <= 40 => lossy(t),
        _ => return Err("bad_title"),
    };
    let mut data = dict(vec![
        ("title", s(&py::strip(&title))),
        ("message", s(&py::split_ws(&message).join(" "))),
    ]);
    if py::is_true(request.get("urgent")) {
        set(
            &mut data,
            "data",
            dict(vec![
                (
                    "push",
                    dict(vec![("interruption-level", s("time-sensitive"))]),
                ),
                ("priority", s("high")),
                ("ttl", int(0)),
            ]),
        );
    }
    Ok((service, data))
}

fn reason_row(ok: bool, reason: Option<&str>) -> Value {
    match reason {
        None => dict(vec![("ok", Value::Bool(ok))]),
        Some(r) => dict(vec![("ok", Value::Bool(ok)), ("reason", s(r))]),
    }
}

/// `load_map` for notify: (SystemExit, ValueError, OSError) are `map_unreadable`.
fn notify_map(ctx: &mut Ctx, args: &Args) -> Result<Option<Value>, PyErr> {
    match load_map(ctx, &args.map) {
        Ok(home) => Ok(Some(home)),
        Err(e) if e.name == "SystemExit" || e.is_value_error() || e.is_oserror() => {
            print(&dumps(&reason_row(false, Some("map_unreadable")), None))?;
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn notify_rest(ctx: &mut Ctx, home: &Value) -> Result<Result<Rest, &'static str>, PyErr> {
    match token_for(ctx, home) {
        Ok(token) => Ok(Ok(Rest::new(&upstream_url(home)?, &token))),
        Err(e) if e.name == "SystemExit" => Ok(Err("no_token")),
        Err(e) => Err(e),
    }
}

fn cmd_notify(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    use std::io::Read;
    let mut raw = Vec::new();
    crate::best_effort::note(
        "read stdin",
        std::io::stdin().take(16 * 1024 * 4).read_to_end(&mut raw),
    );
    let text_cp = decode_surrogateescape(&raw);
    let text_cp: Vec<u32> = text_cp.into_iter().take(16 * 1024).collect();
    let text_cp = pyjson::universal_newlines(&text_cp);
    let request = if text_cp.is_empty() {
        Value::Null
    } else {
        pyjson::loads(&text_cp).unwrap_or(Value::Null)
    };
    let Some(home) = notify_map(ctx, args)? else {
        return Ok(3);
    };
    let answer = match notify_payload(&request) {
        Err(reason) => reason_row(false, Some(reason)),
        Ok((service, data)) => match notify_rest(ctx, &home)? {
            Err(reason) => reason_row(false, Some(reason)),
            Ok(rest) => match rest.call("notify", &service, &data) {
                Ok(_) => reason_row(true, None),
                Err(e) if e.is_permission() => reason_row(false, Some("upstream_refused")),
                Err(e) if e.is_oserror() || e.is_value_error() => {
                    reason_row(false, Some("unreachable"))
                }
                Err(e) => return Err(e),
            },
        },
    };
    let ok = answer.get("ok").is_some_and(Value::truthy);
    print(&dumps(&answer, None))?;
    Ok(if ok { 0 } else { 1 })
}

fn cmd_notify_services(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let Some(home) = notify_map(ctx, args)? else {
        return Ok(3);
    };
    let answer = match notify_rest(ctx, &home)? {
        Err(reason) => reason_row(false, Some(reason)),
        Ok(rest) => match rest.services() {
            Err(e) if e.is_permission() => reason_row(false, Some("upstream_refused")),
            Err(e) if e.is_oserror() || e.is_value_error() => {
                reason_row(false, Some("unreachable"))
            }
            Err(e) => return Err(e),
            Ok(Some(Value::List(entries))) => {
                let mut names: Vec<String> = Vec::new();
                for entry in &entries {
                    let notify =
                        matches!(entry.get("domain"), Some(Value::Str(d)) if lossy(d) == "notify");
                    if let (true, Some(Value::Dict(services))) = (notify, entry.get("services")) {
                        names.extend(
                            services
                                .iter()
                                .map(|(k, _)| lossy(k))
                                .filter(|n| notify_service_ok(n)),
                        );
                    }
                }
                names.sort();
                names.dedup();
                let phones: Vec<String> = names
                    .iter()
                    .filter(|n| n.starts_with("mobile_app_"))
                    .cloned()
                    .collect();
                let others: Vec<String> = names
                    .iter()
                    .filter(|n| !n.starts_with("mobile_app_"))
                    .cloned()
                    .collect();
                dict(vec![
                    ("ok", Value::Bool(true)),
                    ("phones", py::list_s(&phones)),
                    ("others", py::list_s(&others)),
                    (
                        "suggested",
                        if phones.len() == 1 {
                            s(&phones[0])
                        } else {
                            Value::Null
                        },
                    ),
                ])
            }
            Ok(_) => reason_row(false, Some("bad_answer")),
        },
    };
    let ok = answer.get("ok").is_some_and(Value::truthy);
    print(&dumps(&answer, None))?;
    Ok(if ok { 0 } else { 1 })
}
