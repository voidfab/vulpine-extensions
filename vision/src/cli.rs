//! The command line (argparse's tables, the prog `visionctl`) and the five verbs' `cmd_*` functions.

use std::io::Write;

use vulpine_home::argparse::{Exit, Kind, Namespace, Opt, Parser};
use vulpine_home::py;
use vulpine_home::pyjson::Value;

use crate::camera::{camera_rows, load_map, place_of, read_env, resolve_camera, ring_frames_dir};
use crate::change::{change, frigate_rows, ChangeAsk};
use crate::clip::{clip_frames, ClipAsk};
use crate::frames::FramesAsk;
use crate::look::{look_place, sweep, Ask, LookOpts};
use crate::tag::{parse_tag_ids, tag_rows, DETECTOR_MISSING};
use crate::{crash, emit, field, help, opt, s, Ctx, Py};
use vulpine_helper_support::best_effort;

const fn opt_of(names: &'static [&'static str], kind: Kind, dest: &'static str) -> Opt {
    Opt {
        names,
        kind,
        dest,
        required: false,
    }
}

const fn store(names: &'static [&'static str], dest: &'static str) -> Opt {
    opt_of(names, Kind::Store, dest)
}

const fn int(names: &'static [&'static str], dest: &'static str) -> Opt {
    opt_of(names, Kind::StoreInt, dest)
}

const CAMERA: Opt = store(&["--camera"], "camera");
const PLACE: Opt = store(&["--place"], "place");
const SUBJECT: Opt = store(&["--subject"], "subject");
const TIMEOUT: Opt = opt_of(&["--timeout"], Kind::StoreFloat, "timeout");
const HEIGHT: Opt = int(&["--height"], "height");
const MAX_TOKENS: Opt = int(&["--max-tokens"], "max_tokens");

static CAMERAS: Parser = Parser {
    prog: "visionctl cameras",
    usage: help::CAMERAS_USAGE,
    help: help::CAMERAS_HELP,
    opts: &[
        SUBJECT,
        opt_of(&["--stream-key"], Kind::StoreTrue, "stream_key"),
    ],
    commands: &[],
};
static DESCRIBE: Parser = Parser {
    prog: "visionctl describe",
    usage: help::DESCRIBE_USAGE,
    help: help::DESCRIBE_HELP,
    opts: &[
        CAMERA,
        PLACE,
        SUBJECT,
        store(&["--question"], "question"),
        int(&["--fresh-within-s"], "fresh_within_s"),
        opt_of(&["--all"], Kind::StoreTrue, "all"),
        HEIGHT,
        MAX_TOKENS,
        int(&["--budget-ms"], "budget_ms"),
        TIMEOUT,
        store(&["--save"], "save"),
        store(&["--event"], "event"),
        opt_of(&["--clip"], Kind::StoreTrue, "clip"),
        int(&["--clip-frames"], "clip_frames"),
        store(&["--clip-out"], "clip_out"),
        opt_of(&["--clip-max-mb"], Kind::StoreFloat, "clip_max_mb"),
        opt_of(&["--progress"], Kind::StoreTrue, "progress"),
    ],
    commands: &[],
};
static FRAMES: Parser = Parser {
    prog: "visionctl frames",
    usage: help::FRAMES_USAGE,
    help: help::FRAMES_HELP,
    opts: &[
        Opt {
            names: &["--out"],
            kind: Kind::Store,
            dest: "out",
            required: true,
        },
        HEIGHT,
        TIMEOUT,
        store(&["--event"], "event"),
        SUBJECT,
        store(&["--subjects"], "subjects"),
        store(&["--where"], "where"),
        PLACE,
        int(&["--workers"], "workers"),
    ],
    commands: &[],
};
static CHANGE: Parser = Parser {
    prog: "visionctl change",
    usage: help::CHANGE_USAGE,
    help: help::CHANGE_HELP,
    opts: &[
        CAMERA,
        PLACE,
        SUBJECT,
        opt_of(&["--events"], Kind::Store2, "events"),
        HEIGHT,
        opt_of(&["--mask-overlay"], Kind::StoreTrue, "mask_overlay"),
        opt_of(&["--source"], Kind::Choice(&["clean", "baked"]), "source"),
        opt_of(
            &["--third-answer", "--no-third-answer"],
            Kind::BoolOptional,
            "third_answer",
        ),
        MAX_TOKENS,
        TIMEOUT,
    ],
    commands: &[],
};
static TAG: Parser = Parser {
    prog: "visionctl tag",
    usage: help::TAG_USAGE,
    help: help::TAG_HELP,
    opts: &[
        CAMERA,
        PLACE,
        SUBJECT,
        opt_of(
            &["--family"],
            Kind::Choice(&["tag16h5", "tag25h9", "tag36h11"]),
            "family",
        ),
        Opt {
            names: &["--ids"],
            kind: Kind::Store,
            dest: "ids",
            required: true,
        },
        int(&["--frames"], "frames"),
        HEIGHT,
        TIMEOUT,
        store(&["--fixture"], "fixture"),
    ],
    commands: &[],
};
static TOP: Parser = Parser {
    prog: "visionctl",
    usage: help::TOP_USAGE,
    help: help::TOP_HELP,
    opts: &[store(&["--env"], "env"), store(&["--map"], "map")],
    commands: &[
        ("cameras", &CAMERAS),
        ("describe", &DESCRIBE),
        ("frames", &FRAMES),
        ("change", &CHANGE),
        ("tag", &TAG),
    ],
};

fn print_exit(exit: &Exit) -> i32 {
    if !exit.stdout.is_empty() {
        let mut out = std::io::stdout().lock();
        best_effort::said(out.write_all(exit.stdout.as_bytes()));
        best_effort::said(out.flush());
    }
    if !exit.stderr.is_empty() {
        best_effort::said(std::io::stderr().write_all(exit.stderr.as_bytes()));
    }
    exit.code
}

/// The process: exit code.
pub fn run_main(args: &[String]) -> i32 {
    let mut ctx = match Ctx::from_env() {
        Ok(c) => c,
        Err(line) => return crash(&line),
    };
    let ns = match TOP.parse(args) {
        Ok(ns) => ns,
        Err(exit) => return print_exit(&exit),
    };
    let ran = match ns.command.unwrap_or("") {
        "cameras" => cmd_cameras(&ctx, &ns),
        "describe" => cmd_describe(&mut ctx, &ns),
        "frames" => cmd_frames(&mut ctx, &ns),
        "change" => cmd_change(&mut ctx, &ns),
        _ => cmd_tag(&ctx, &ns),
    };
    match ran {
        Ok(code) => code,
        Err(e) => crash(&e.last_line()),
    }
}

/// A non-empty string option (`args.x or ...` reads an empty one as unset).
fn given<'a>(ns: &'a Namespace, dest: &str) -> Option<&'a str> {
    ns.str(dest).filter(|v| !v.is_empty())
}

fn map_path<'a>(ctx: &'a Ctx, ns: &'a Namespace) -> &'a str {
    ns.str("map").unwrap_or(&ctx.default_map)
}

fn env_path<'a>(ctx: &'a Ctx, ns: &'a Namespace) -> &'a str {
    ns.str("env").unwrap_or(&ctx.default_env)
}

fn cmd_cameras(ctx: &Ctx, ns: &Namespace) -> Py<i32> {
    let home = load_map(map_path(ctx, ns))?;
    let mut rows = camera_rows(&home)?;
    let refuse = |error: &str| {
        emit(&py::dict(vec![
            ("ok", Value::Bool(false)),
            ("error", s(error)),
        ]));
        Ok(1)
    };
    if let Some(subject) = ns.str("subject") {
        let expected = s(subject);
        rows.retain(|row| row.get("subject") == Some(&expected));
        match rows.len() {
            0 => return refuse("unknown_camera"),
            1 => {}
            _ => return refuse("ambiguous_camera"),
        }
    }
    if ns.flag("stream_key") {
        if ns.str("subject").is_none() {
            return refuse("unknown_camera");
        }
        let Ok(env) = read_env(env_path(ctx, ns)) else {
            return refuse("camera_unavailable");
        };
        let Some(url) = env.get("FRIGATE_URL").filter(|url| !url.is_empty()) else {
            return refuse("camera_unavailable");
        };
        let mut frigate = crate::hops::Frigate::new(
            url,
            env.get("FRIGATE_USER"),
            env.get("FRIGATE_PASSWORD"),
            5.0,
        );
        return match crate::restream::lookup(&rows[0], &home, &mut frigate).as_deref() {
            Ok([key]) => {
                emit(&py::dict(vec![
                    ("ok", Value::Bool(true)),
                    ("stream_key", s(key)),
                ]));
                Ok(0)
            }
            Ok(keys) if !keys.is_empty() => refuse("ambiguous_camera"),
            _ => refuse("camera_unavailable"),
        };
    }
    emit(&py::dict(vec![
        ("ok", Value::Bool(true)),
        ("cameras", Value::List(rows)),
    ]));
    Ok(0)
}

fn cmd_describe(ctx: &mut Ctx, ns: &Namespace) -> Py<i32> {
    let height = ns.int("height").unwrap_or("360").to_string();
    let timeout = crate::clamp_timeout(ns.float("timeout").unwrap_or(10.0), 10.0);
    if ns.flag("clip") {
        let Some(event) = given(ns, "event") else {
            emit(&py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("clip_needs_event")),
                ("message", s("--clip reads one event: pass --event <id>")),
            ]));
            return Ok(1);
        };
        let env = read_env(env_path(ctx, ns))?;
        let root = ns.str("clip_out").unwrap_or(&ctx.clip_root).to_string();
        let mb = ns.float("clip_max_mb").unwrap_or(64.0);
        let max_bytes = if !mb.is_finite() || mb <= 0.0 {
            0
        } else {
            (mb * 1024.0 * 1024.0).min(512.0 * 1024.0 * 1024.0).trunc() as i64
        };
        let ask = ClipAsk {
            count: crate::lit_i64(ns.int("clip_frames").unwrap_or("8")),
            height: &height,
            timeout,
            max_bytes,
        };
        let (receipt, code) = clip_frames(ctx, event, &env, &root, &ask)?;
        emit(&receipt);
        return Ok(code);
    }
    let env = read_env(env_path(ctx, ns))?;
    let home_map = load_map(map_path(ctx, ns))?;
    let rows = camera_rows(&home_map)?;
    let question = given(ns, "question").unwrap_or(crate::DEFAULT_QUESTION);
    let ask = Ask {
        question,
        timeout,
        height: &height,
        max_tokens: ns.int("max_tokens").unwrap_or("80"),
    };
    let progress = ns
        .flag("progress")
        .then_some(&crate::look::stderr_progress_emitter as crate::look::ProgressFn<'static>);
    if ns.flag("all") {
        let budget = ns.int("budget_ms").unwrap_or("0");
        let ring_dir = ctx.ring_frames_dir.clone();
        let receipt = sweep(
            ctx,
            &rows,
            &env,
            &ask,
            (crate::lit_i64(budget), budget),
            &ring_dir,
            progress,
        )?;
        let ok = field(&receipt, "ok").truthy();
        emit(&receipt);
        return Ok(if ok { 0 } else { 2 });
    }
    let picked = resolve_camera(&rows, ns.str("camera"), ns.str("place"), ns.str("subject"))?;
    let Some(picked) = picked.filter(|p| field(&p.row, "camera").truthy()) else {
        emit(&py::dict(vec![
            ("ok", Value::Bool(false)),
            ("error", s("unknown_camera")),
            (
                "message",
                s("no camera matches; name a place, subject or camera"),
            ),
            ("cameras", Value::List(rows)),
        ]));
        return Ok(1);
    };
    let asked = given(ns, "place")
        .or_else(|| given(ns, "camera"))
        .or_else(|| given(ns, "subject"))
        .or_else(|| ns.str("subject"));
    let ring_dir = ring_frames_dir(&home_map, &ctx.ring_frames_dir)?;
    let fresh = ns
        .int("fresh_within_s")
        .map(|digits| (crate::lit_i64(digits), digits));
    let opts = LookOpts {
        save: ns.str("save"),
        event_id: ns.str("event"),
        ring_dir: &ring_dir,
        fresh_within: fresh,
        progress,
    };
    let (receipt, code) = look_place(ctx, &rows, &picked, asked, &env, &ask, opts)?;
    emit(&receipt);
    Ok(code)
}

/// `--subjects a, b,` as its subjects, each trimmed, empty ones dropped (an empty list asks for no camera).
fn subject_list(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(str::to_string)
        .collect()
}

fn cmd_frames(ctx: &mut Ctx, ns: &Namespace) -> Py<i32> {
    let env = read_env(env_path(ctx, ns))?;
    let home_map = load_map(map_path(ctx, ns))?;
    let rows = camera_rows(&home_map)?;
    let event_subject;
    let event = match given(ns, "event") {
        Some(id) => {
            event_subject =
                given(ns, "subject").map_or_else(|| format!("event-{id}"), str::to_string);
            Some((id, event_subject.as_str()))
        }
        None => None,
    };
    let out = crate::pure_path(&crate::expanduser(ns.str("out").unwrap_or("")));
    let ring_dir = ring_frames_dir(&home_map, &ctx.ring_frames_dir)?;
    let max_workers = ns.int("workers").map(crate::lit_i64);
    if let Err(e) = crate::frames::resolve_frames_workers(max_workers, ctx.fixed_time) {
        emit(&py::dict(vec![
            ("ok", Value::Bool(false)),
            ("error", s("bad_args")),
            ("message", s(&e.msg)),
        ]));
        return Ok(1);
    }
    let ask = FramesAsk {
        out_dir: &out,
        height: ns.int("height").unwrap_or("240"),
        timeout: crate::clamp_timeout(ns.float("timeout").unwrap_or(5.0), 5.0),
        event,
        ring_dir: &ring_dir,
        // `--subject` with no `--event` is one camera's large frame.
        only: event.is_none().then(|| given(ns, "subject")).flatten(),
        // `--subjects a,b` with no `--event` is those cameras' thumbnails only.
        subjects: event
            .is_none()
            .then(|| ns.str("subjects"))
            .flatten()
            .map(subject_list),
        where_query: ns.str("where"),
        place: ns.str("place"),
        max_workers,
    };
    let receipt = crate::frames::frames(ctx, &rows, &env, &ask)?;
    let ok = field(&receipt, "ok").truthy();
    let unknown = field(&receipt, "error") == s("unknown_camera");
    emit(&receipt);
    Ok(if ok {
        0
    } else if unknown {
        1
    } else {
        2
    })
}

fn cmd_change(ctx: &mut Ctx, ns: &Namespace) -> Py<i32> {
    let env = read_env(env_path(ctx, ns))?;
    let rows = camera_rows(&load_map(map_path(ctx, ns))?)?;
    let picked = resolve_camera(&rows, ns.str("camera"), ns.str("place"), ns.str("subject"))?;
    let Some(picked) =
        picked.filter(|p| field(&p.row, "camera").truthy() && field(&p.row, "source") != s("ring"))
    else {
        emit(&py::dict(vec![
            ("ok", Value::Bool(false)),
            ("error", s("unknown_camera")),
            (
                "message",
                s("no Frigate camera matches; name a camera, place or subject"),
            ),
            ("cameras", frigate_rows(&rows)),
        ]));
        return Ok(1);
    };
    let ask = ChangeAsk {
        events: ns.list("events"),
        timeout: crate::clamp_timeout(ns.float("timeout").unwrap_or(10.0), 10.0),
        height: ns.int("height").unwrap_or("360"),
        max_tokens: ns.int("max_tokens").unwrap_or("60"),
        mask: ns.flag("mask_overlay"),
        clean: ns.str("source") == Some("clean"),
        third_answer: ns.bool("third_answer").unwrap_or(true),
    };
    let (receipt, code) = change(ctx, &picked.row, &env, &ask)?;
    emit(&receipt);
    Ok(code)
}

fn cmd_tag(ctx: &Ctx, ns: &Namespace) -> Py<i32> {
    let family = ns.str("family").unwrap_or("tag16h5");
    let ids = match parse_tag_ids(ns.str("ids").unwrap_or(""), family) {
        Ok(ids) => ids,
        Err(message) => {
            emit(&py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("bad_ids")),
                ("message", s(&message)),
            ]));
            return Ok(1);
        }
    };
    let fixture = given(ns, "fixture");
    let mut row: Option<Value> = None;
    if fixture.is_none() {
        let rows = camera_rows(&load_map(map_path(ctx, ns))?)?;
        let picked = resolve_camera(&rows, ns.str("camera"), ns.str("place"), ns.str("subject"))?;
        let Some(picked) = picked
            .filter(|p| field(&p.row, "camera").truthy() && field(&p.row, "source") != s("ring"))
        else {
            emit(&py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("unknown_camera")),
                (
                    "message",
                    s("no Frigate camera matches; name a camera, place or subject, or pass --fixture"),
                ),
            ]));
            return Ok(1);
        };
        row = Some(picked.row);
    }
    let camera = row
        .as_ref()
        .map(|r| field(r, "camera"))
        .filter(Value::truthy)
        .unwrap_or_else(|| opt(ns.str("camera")));
    let receipt = py::dict(vec![
        ("ok", Value::Bool(false)),
        ("error", s("detector_unavailable")),
        ("camera", camera),
        ("place", row.as_ref().map_or(Value::Null, place_of)),
        (
            "subject",
            row.as_ref().map_or(Value::Null, |r| field(r, "subject")),
        ),
        ("family", s(family)),
        (
            "source",
            s(if fixture.is_some() {
                "fixture"
            } else {
                "frigate"
            }),
        ),
        ("message", s(DETECTOR_MISSING)),
        ("tags", tag_rows(&ids, "detector_unavailable")),
    ]);
    emit(&receipt);
    Ok(4)
}
