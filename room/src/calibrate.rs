//! `roomctl calibrate`, a room's clip volume heard by the operator in the room.
//! A soundbar may play a clip at one level fine over the TV and far too quietly with the TV off.
//!
//!     roomctl calibrate --room living-room [--levels 25,33,41,50] [--gap-s 2] [--dry-run]
//!     roomctl calibrate --room living-room --pick 41 [--state idle]
//!
//! The first form speaks "Level N." once per level (an asked volume, so no offset applies; every level at or under
//! the room's `max_volume`; by default four steps from the room's volume to its ceiling) and records the levels and
//! the state the player was in (`volume_state`: tv / music / idle) under the state folder. The second turns the
//! level the operator picked into an offset for that state (`clip_offset_idle` = pick - the room's volume) and writes
//! it into a proposed rooms-file patch beside the record; the rooms file itself is never written. Run it twice for a
//! TV room: once with the TV off, once with it on.

use crate::clip_volume::{max_volume, State};
use crate::pyjson::{self, str_of, Value};
use crate::{get_or, join, obj, py_int_of, s, set, Fail, Run, R};

const USAGE: &str = "usage: roomctl calibrate --room ROOM [--levels A,B,C,D] [--gap-s S] [--puck-room ROOM] [--no-puck] [--dry-run]\n       roomctl calibrate --room ROOM --pick N [--state tv|music|idle]\n";

/// The levels a run plays: the ones given (each 0..=max), else four steps from the room's volume to its ceiling.
pub fn levels(base: i64, max: i64, given: Option<&str>) -> Result<Vec<i64>, String> {
    if max < 0 {
        return Err(format!("max_volume {max} is outside 0..=100"));
    }
    let mut out: Vec<i64> = match given {
        Some(list) => list
            .split(',')
            .map(|w| {
                let Ok(level) = w.trim().parse::<i64>() else {
                    return Err(format!("--levels: {w:?} is not a whole number"));
                };
                Ok(level)
            })
            .collect::<Result<_, _>>()?,
        None => {
            let low = base.clamp(0, max);
            let span = i128::from(max) - i128::from(low);
            (0..4i128)
                .map(|i| (i128::from(low) + span * i / 3) as i64)
                .collect()
        }
    };
    if let Some(over) = out.iter().find(|&&l| !(0..=max).contains(&l)) {
        return Err(format!(
            "level {over} is outside 0..={max} (the room's max_volume)"
        ));
    }
    out.dedup();
    if out.is_empty() {
        return Err("--levels names no level".to_string());
    }
    Ok(out)
}

/// The rooms-file key a pick in `state` sets (no state read: the plain `clip_offset`).
pub fn offset_key(state: Option<State>) -> String {
    state.map_or_else(
        || "clip_offset".to_string(),
        |s| format!("clip_offset_{}", s.word()),
    )
}

/// The proposed patch with `room`'s `key` set to `offset` (a `{"targets": {room: {...}}}` merge).
pub fn merged(patch: Option<Value>, room: &str, key: &str, offset: i64) -> Value {
    let mut patch = match patch {
        Some(p @ Value::Dict(_)) => p,
        _ => obj(vec![]),
    };
    let mut targets = match patch.get("targets") {
        Some(t @ Value::Dict(_)) => t.clone(),
        _ => obj(vec![]),
    };
    let mut row = match targets.get(room) {
        Some(r @ Value::Dict(_)) => r.clone(),
        _ => obj(vec![]),
    };
    set(&mut row, key, Value::int(offset));
    set(&mut targets, room, row);
    set(&mut patch, "targets", targets);
    patch
}

#[derive(Default)]
pub(crate) struct Opts {
    pub(crate) room: Option<String>,
    pub(crate) levels: Option<String>,
    pub(crate) gap_s: Option<String>,
    pub(crate) pick: Option<String>,
    pub(crate) state: Option<String>,
    pub(crate) puck_room: Option<String>,
    pub(crate) no_puck: bool,
    pub(crate) dry_run: bool,
}

pub(crate) fn parse(argv: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut it = argv.iter();
    while let Some(word) = it.next() {
        let slot = match word.as_str() {
            "--dry-run" => {
                opts.dry_run = true;
                continue;
            }
            "--no-puck" => {
                opts.no_puck = true;
                continue;
            }
            "--room" => &mut opts.room,
            "--levels" => &mut opts.levels,
            "--gap-s" => &mut opts.gap_s,
            "--pick" => &mut opts.pick,
            "--state" => &mut opts.state,
            "--puck-room" => &mut opts.puck_room,
            other => return Err(format!("unrecognized argument: {other}")),
        };
        *slot = Some(
            it.next()
                .ok_or_else(|| format!("{word} needs a value"))?
                .clone(),
        );
    }
    Ok(opts)
}

fn refused(error: &str) -> Value {
    obj(vec![("ok", Value::Bool(false)), ("error", s(error))])
}

fn record_path_in(state_dir: &str, room: &str) -> R<String> {
    if !crate::ambience::store::valid_id(room) {
        return Err(Fail::Py(crate::PyErr::new(
            "ValueError",
            format!("invalid room id: {room:?}"),
        )));
    }
    Ok(join(
        &join(state_dir, "calibration"),
        &format!("{room}.json"),
    ))
}

fn record_path(room: &str) -> R<String> {
    record_path_in(&crate::paths().state_dir, room)
}

fn patch_path() -> String {
    join(
        &join(&crate::paths().state_dir, "calibration"),
        "rooms-patch.json",
    )
}

fn read_json(path: &str) -> Option<Value> {
    let text = crate::read_text(path).ok()?;
    pyjson::loads(&text).ok()
}

fn write_json(path: &str, value: &Value) -> R<()> {
    crate::mkdirs(&crate::parent(path))?;
    let mut text = pyjson::dumps(value, Some(1));
    text.push('\n');
    crate::byte_range::write_atomic_0600(path, text.as_bytes())
        .map_err(|e| crate::os_err_file(&e, path))
}

/// One speak's receipt: roomctl's own `speak` run, parsed back.
fn speak(room: &str, level: i64, dry_run: bool) -> Value {
    let mut argv: Vec<String> = ["speak", "--room", room, "--text"]
        .iter()
        .map(|w| w.to_string())
        .collect();
    argv.extend([
        format!("Level {level}."),
        "--volume".to_string(),
        level.to_string(),
        "--settle-s".to_string(),
        "1".to_string(),
    ]);
    if dry_run {
        argv.push("--dry-run".to_string());
    }
    let run = crate::run(&argv);
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    pyjson::loads(&str_of(&text)).unwrap_or_else(|_| refused(&format!("speak exited {}", run.code)))
}

/// Build argv for the one puck-path calibration clip played beside the room-speak ladder.
pub(crate) fn puck_clip_argv(
    room: &str,
    puck_room: Option<&str>,
    base: i64,
    dry_run: bool,
) -> Vec<String> {
    let target_room = puck_room.unwrap_or(room);
    let mut argv: Vec<String> = ["speak", "--room", target_room, "--text"]
        .iter()
        .map(|w| w.to_string())
        .collect();
    argv.extend([
        format!("Puck path check, level {base}."),
        "--base-volume".to_string(),
        base.to_string(),
        "--settle-s".to_string(),
        "1".to_string(),
    ]);
    if puck_room.is_none() {
        argv.push("--no-stream".to_string());
    }
    if dry_run {
        argv.push("--dry-run".to_string());
    }
    argv
}

fn speak_puck_clip(room: &str, puck_room: Option<&str>, base: i64, dry_run: bool) -> Value {
    let argv = puck_clip_argv(room, puck_room, base, dry_run);
    let run = crate::run(&argv);
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    pyjson::loads(&str_of(&text)).unwrap_or_else(|_| refused(&format!("speak exited {}", run.code)))
}

fn play(room: &str, target: &Value, opts: &Opts) -> R<(Value, i32)> {
    let base = py_int_of(&get_or(target, "volume", Value::int(25))?)?;
    let max = max_volume(target);
    let levels = match levels(base, max, opts.levels.as_deref()) {
        Ok(l) => l,
        Err(e) => return Ok((refused(&e), 2)),
    };
    let gap = match opts.gap_s.as_deref().map(|g| g.trim().parse::<f64>()) {
        None => 2.0,
        Some(Ok(g)) if (0.0..=30.0).contains(&g) => g,
        Some(_) => return Ok((refused("--gap-s must be 0 to 30 seconds"), 2)),
    };
    let mut rows = Vec::new();
    let mut state = Value::Null;
    for (i, &level) in levels.iter().enumerate() {
        if i > 0 {
            crate::sleep(gap);
        }
        let receipt = speak(room, level, opts.dry_run);
        if matches!(state, Value::Null) {
            state = receipt.get("volume_state").cloned().unwrap_or(Value::Null);
        }
        rows.push(obj(vec![
            ("level", Value::int(level)),
            (
                "ok",
                receipt.get("ok").cloned().unwrap_or(Value::Bool(false)),
            ),
            (
                "volume_played",
                receipt.get("volume_played").cloned().unwrap_or(Value::Null),
            ),
            (
                "volume_state",
                receipt.get("volume_state").cloned().unwrap_or(Value::Null),
            ),
            (
                "error",
                receipt.get("error").cloned().unwrap_or(Value::Null),
            ),
        ]));
    }
    let puck_clip = if opts.no_puck {
        Value::Null
    } else {
        if gap > 0.0 {
            crate::sleep(gap);
        }
        let target_puck = opts.puck_room.as_deref().or_else(|| {
            target
                .get("puck_room")
                .and_then(|v| match v {
                    Value::Str(t) => Some(crate::pyjson::lossy(t)),
                    _ => None,
                })
                .as_deref()
                .map(|_| "")
        });
        let configured_puck = target.get("puck_room").and_then(|v| match v {
            Value::Str(t) => {
                let s = crate::pyjson::lossy(t);
                (!s.trim().is_empty()).then_some(s)
            }
            _ => None,
        });
        let _ = target_puck;
        let puck_room = opts.puck_room.as_deref().or(configured_puck.as_deref());
        let receipt = speak_puck_clip(room, puck_room, base, opts.dry_run);
        if matches!(state, Value::Null) {
            state = receipt.get("volume_state").cloned().unwrap_or(Value::Null);
        }
        obj(vec![
            ("room", s(puck_room.unwrap_or(room))),
            ("path", s("puck")),
            ("base_volume", Value::int(base)),
            (
                "ok",
                receipt.get("ok").cloned().unwrap_or(Value::Bool(false)),
            ),
            (
                "volume_played",
                receipt.get("volume_played").cloned().unwrap_or(Value::Null),
            ),
            (
                "volume_source",
                receipt.get("volume_source").cloned().unwrap_or(Value::Null),
            ),
            (
                "volume_state",
                receipt.get("volume_state").cloned().unwrap_or(Value::Null),
            ),
            (
                "volume_offset",
                receipt.get("volume_offset").cloned().unwrap_or(Value::Null),
            ),
            (
                "error",
                receipt.get("error").cloned().unwrap_or(Value::Null),
            ),
        ])
    };
    let puck_ok =
        matches!(puck_clip, Value::Null) || puck_clip.get("ok").is_some_and(|v| v.truthy());
    let all_ok = rows.iter().all(|r| r.get("ok").is_some_and(|v| v.truthy())) && puck_ok;
    let record = obj(vec![
        ("ts", s(&crate::stamp())),
        ("room", s(room)),
        ("state", state),
        ("volume", Value::int(base)),
        ("max_volume", Value::int(max)),
        ("dry_run", Value::Bool(opts.dry_run)),
        ("levels", Value::List(rows)),
        ("puck_clip", puck_clip),
    ]);
    let path = record_path(room)?;
    write_json(&path, &record)?;
    let mut out = record;
    set(&mut out, "ok", Value::Bool(all_ok));
    set(&mut out, "record", s(&path));
    set(
        &mut out,
        "next",
        s(&format!(
            "roomctl calibrate --room {room} --pick <the lowest level you heard clearly>"
        )),
    );
    Ok((out, if all_ok { 0 } else { 3 }))
}

fn pick(room: &str, target: &Value, opts: &Opts, picked: &str) -> R<(Value, i32)> {
    let Ok(level) = picked.trim().parse::<i64>() else {
        return Ok((refused("--pick must be a whole number"), 2));
    };
    let max = max_volume(target);
    if !(0..=max).contains(&level) {
        return Ok((
            refused(&format!(
                "--pick {level} is outside 0..={max} (the room's max_volume)"
            )),
            2,
        ));
    }
    let record = read_json(&record_path(room)?);
    let state_word = match (&opts.state, record.as_ref().and_then(|r| r.get("state"))) {
        (Some(word), _) => Some(word.clone()),
        (None, Some(Value::Str(w))) => Some(crate::pyjson::lossy(w)),
        _ => None,
    };
    let state = match state_word.as_deref() {
        None => None,
        Some(word) => match State::from_word(word) {
            Some(state) => Some(state),
            None => return Ok((refused("--state must be tv, music or idle"), 2)),
        },
    };
    let base = py_int_of(&get_or(target, "volume", Value::int(25))?)?;
    let offset = level.saturating_sub(base);
    let key = offset_key(state);
    let path = patch_path();
    let patch = merged(read_json(&path), room, &key, offset);
    write_json(&path, &patch)?;
    let mut out = obj(vec![
        ("ok", Value::Bool(true)),
        ("room", s(room)),
        ("state", state.map_or(Value::Null, |s| crate::s(s.word()))),
        ("pick", Value::int(level)),
        ("volume", Value::int(base)),
        ("key", s(&key)),
        ("offset", Value::int(offset)),
        ("patch_file", s(&path)),
        ("patch", patch),
    ]);
    if level == max {
        set(&mut out, "note", s("the pick is the room's max_volume: if that was still too quiet, raise max_volume first"));
    }
    Ok((out, 0))
}

fn calibrate(opts: &Opts) -> R<(Value, i32)> {
    let Some(name) = opts.room.as_deref().filter(|r| !r.trim().is_empty()) else {
        return Ok((refused("calibrate needs --room"), 2));
    };
    let rooms = crate::load_rooms()?;
    let (room, target) = crate::resolve_room(&rooms, name)?;
    match opts.pick.as_deref() {
        Some(picked) => pick(&room, &target, opts, picked),
        None => play(&room, &target, opts),
    }
}

/// `roomctl calibrate ...`: the receipt on stdout, 2 for a usage refusal, 3 when a level did not play.
pub fn run(argv: &[String]) -> Run {
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        return Run {
            code: 0,
            stdout: USAGE.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
    }
    let opts = match parse(argv) {
        Ok(o) => o,
        Err(e) => {
            return Run {
                code: 2,
                stdout: Vec::new(),
                stderr: format!("{USAGE}roomctl calibrate: error: {e}\n").into_bytes(),
            }
        }
    };
    match calibrate(&opts) {
        Ok((receipt, code)) => Run {
            code,
            stdout: crate::printed(&receipt),
            stderr: Vec::new(),
        },
        Err(Fail::Exit(text)) => Run {
            code: 1,
            stdout: Vec::new(),
            stderr: format!("{text}\n").into_bytes(),
        },
        Err(Fail::Py(e)) => Run {
            code: 1,
            stdout: Vec::new(),
            stderr: crate::traceback(&e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_plays_four_steps_up_to_the_ceiling_and_never_over_it() {
        assert_eq!(levels(25, 50, None), Ok(vec![25, 33, 41, 50]));
        assert_eq!(levels(25, 25, None), Ok(vec![25]));
        assert_eq!(
            levels(60, 50, None),
            Ok(vec![50]),
            "a row volume over its ceiling starts at it"
        );
        assert_eq!(levels(25, 50, Some("30, 40")), Ok(vec![30, 40]));
        assert!(
            levels(25, 50, Some("30,55")).is_err(),
            "a level over max_volume"
        );
        assert!(levels(25, 50, Some("loud")).is_err());
    }

    #[test]
    fn a_pick_becomes_the_states_offset_in_a_merged_patch() {
        assert_eq!(offset_key(Some(State::Idle)), "clip_offset_idle");
        assert_eq!(offset_key(None), "clip_offset");
        let first = merged(None, "living-room", "clip_offset_idle", 16);
        let both = merged(Some(first), "living-room", "clip_offset_tv", 0);
        let kitchen = merged(Some(both), "kitchen", "clip_offset", 4);
        assert_eq!(
            pyjson::dumps(&kitchen, None),
            r#"{"targets": {"living-room": {"clip_offset_idle": 16, "clip_offset_tv": 0}, "kitchen": {"clip_offset": 4}}}"#
        );
    }

    #[test]
    fn the_arguments_parse_and_a_stray_one_is_refused() {
        let argv: Vec<String> = ["--room", "living-room", "--pick", "41", "--dry-run"]
            .iter()
            .map(|w| w.to_string())
            .collect();
        let opts = parse(&argv).expect("parsed");
        assert_eq!(opts.room.as_deref(), Some("living-room"));
        assert_eq!(opts.pick.as_deref(), Some("41"));
        assert!(opts.dry_run);
        assert!(parse(&["--loud".to_string()]).is_err());
        assert!(parse(&["--room".to_string()]).is_err());

        let puck_opts = parse(
            &[
                "--room",
                "living-room",
                "--puck-room",
                "living-puck",
                "--no-puck",
            ]
            .iter()
            .map(|w| w.to_string())
            .collect::<Vec<_>>(),
        )
        .expect("puck args");
        assert_eq!(puck_opts.puck_room.as_deref(), Some("living-puck"));
        assert!(puck_opts.no_puck);
        let direct = puck_clip_argv("living-room", None, 25, true);
        assert!(direct.contains(&"--base-volume".to_string()));
        assert!(direct.contains(&"--no-stream".to_string()));
        assert!(direct.contains(&"--dry-run".to_string()));
        let via_puck = puck_clip_argv("living-room", Some("living-puck"), 25, false);
        assert_eq!(via_puck[2], "living-puck");
        assert!(!via_puck.contains(&"--no-stream".to_string()));
    }

    #[test]
    fn record_path_rejects_traversal_room_ids() {
        assert!(record_path_in("/state", "../escape").is_err());
        assert!(record_path_in("/state", "a/b").is_err());
        assert!(record_path_in("/state", "").is_err());
        assert_eq!(
            record_path_in("/state", "living-room").ok().as_deref(),
            Some("/state/calibration/living-room.json")
        );
    }
}
