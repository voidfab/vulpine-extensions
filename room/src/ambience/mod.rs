//! `roomctl ambience`: a sound played in a room for a while, with a timer and a fade-out ("rain in
//! the bedroom for forty minutes").
//!
//!     roomctl ambience start --room guest-bedroom --sound rain --minutes 40 [--fade-s 30] [--volume 20]
//!     roomctl ambience stop [--room R] [--sound S]       every play that matches (all when neither is given)
//!     roomctl ambience status [--room R] [--sound S]     what is playing where, until when, and recent plays
//!     roomctl ambience sounds                            the sound set, each with its source and license
//!
//! A verb family with its own small parser. `start` resolves the room through the rooms file like every verb, writes the
//! play's record and starts `roomctl ambience serve --id <id>` detached (serve.rs: the stream is the timer), then
//! waits for the player's first fetch. Every command prints one JSON receipt with a `spoken` line (room names and
//! durations only: never an id, an entity or an address); `start` and `stop` also append it to receipts.jsonl.
//! Exit 0 = done; 1 = the player was told but has not fetched yet; 2 = usage, unknown room or sound, or a room
//! that cannot play a stream; 3 = the player failed.

pub(crate) mod player;
pub(crate) mod serve;
pub mod sound;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use crate::pyjson::{self, str_of, Value};
use crate::{env, envelope, get, index, obj, py_float_of, py_str, s, set, Fail};
use store::{wall_ms, Book, Play, State};

/// The longest play, minutes (a night).
pub const MAX_MINUTES: f64 = 480.0;
pub const DEFAULT_FADE_S: u64 = 30;
pub const MAX_FADE_S: u64 = 600;
pub const SLEEP_PRESET: &str = "sleep";
pub const SLEEP_FADE_S: u64 = 600;
pub const SLEEP_DEFAULT_MINUTES: f64 = 60.0;
/// The ambience volume when neither `--volume` nor the row's `ambience_volume` / `volume` names one.
pub const DEFAULT_VOLUME: i64 = 20;
const DEFAULT_WAIT_S: f64 = 20.0;
/// How long `stop` (and a replacing `start`) waits for a play to settle.
const STOP_WAIT: Duration = Duration::from_secs(12);

pub const USAGE: &str = "usage: roomctl ambience {start,stop,status,sounds} [options]

Play a sound in a room for a while, with a timer and a fade-out.

  roomctl ambience start --room ROOM --sound SOUND [--minutes M] [--preset sleep] [--fade-s S] [--volume V]
  roomctl ambience stop [--room ROOM] [--sound SOUND]
  roomctl ambience status [--room ROOM] [--sound SOUND]
  roomctl ambience sounds

Sounds are synthesized by roomctl (rain, waves, brown-noise, pink-noise,
white-noise): no recording, nothing to license. A sonos_clip room plays
through the same Sonos over UPnP; ha and upnp rooms play as they are; a row's
`ambience` object names another target. The timer survives a gateway restart
(the serving process has its own process group); if it dies, the stream dies
with it and `status` says the play was lost.
";

/// What one command printed and its exit code.
pub struct Outcome {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// The parsed options.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Opts {
    pub verb: String,
    pub room: Option<String>,
    pub sound: Option<String>,
    pub minutes: Option<String>,
    pub fade_s: Option<String>,
    pub volume: Option<String>,
    pub preset: Option<String>,
    pub wait_s: Option<String>,
    pub id: Option<String>,
    pub help: bool,
}

/// `argv` after `ambience`.
pub fn parse(argv: &[String]) -> Result<Opts, String> {
    let mut opts = Opts::default();
    let mut words = argv.iter();
    while let Some(word) = words.next() {
        if word == "-h" || word == "--help" {
            opts.help = true;
            continue;
        }
        let Some(flag) = word.strip_prefix("--") else {
            if opts.verb.is_empty() {
                opts.verb.clone_from(word);
                continue;
            }
            return Err(format!("unexpected argument {word:?}"));
        };
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (flag, None),
        };
        let slot = match name {
            "room" => &mut opts.room,
            "sound" => &mut opts.sound,
            "minutes" => &mut opts.minutes,
            "fade-s" => &mut opts.fade_s,
            "volume" => &mut opts.volume,
            "preset" => &mut opts.preset,
            "wait-s" => &mut opts.wait_s,
            "id" => &mut opts.id,
            other => return Err(format!("unrecognized option --{other}")),
        };
        let value = match inline {
            Some(v) => v,
            None => words
                .next()
                .cloned()
                .ok_or_else(|| format!("--{name} needs a value"))?,
        };
        *slot = Some(value);
    }
    if opts.verb.is_empty() && !opts.help {
        return Err("a verb is required: start, stop, status or sounds".to_string());
    }
    Ok(opts)
}

/// `roomctl ambience ...`: run one verb and print its receipt (the v2 envelope with `full_output`).
pub fn run(argv: &[String], full_output: bool, started: f64) -> Outcome {
    let printed = |receipt: &Value, code: i32| -> Vec<u8> {
        let value = if full_output {
            envelope::wrap("ambience", receipt, code, crate::now_ms() - started)
        } else {
            receipt.clone()
        };
        let compact = full_output || env("ROOMCTL_COMPACT").is_some_and(|v| !v.is_empty());
        let mut text = pyjson::dumps(&value, if compact { None } else { Some(1) });
        text.push('\n');
        text.into_bytes()
    };
    let opts = match parse(argv) {
        Ok(o) => o,
        Err(message) => {
            let receipt = obj(vec![("ok", Value::Bool(false)), ("error", s(&message))]);
            return Outcome {
                code: 2,
                stdout: printed(&receipt, 2),
                stderr: format!("{USAGE}roomctl ambience: error: {message}\n").into_bytes(),
            };
        }
    };
    if opts.help {
        return Outcome {
            code: 0,
            stdout: USAGE.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
    }
    let book = Book::new(&crate::paths().state_dir);
    let result = match opts.verb.as_str() {
        "start" => start(&book, &opts),
        "stop" => stop(&book, &opts),
        "status" => Ok((status(&book, &opts), 0)),
        "sounds" => Ok((sounds(), 0)),
        "serve" => return serve_cmd(&book, &opts),
        other => Ok((
            refusal(&format!(
                "unknown verb {other:?}: start, stop, status or sounds"
            )),
            2,
        )),
    };
    let (receipt, code) = match result {
        Ok(done) => done,
        Err(Fail::Exit(text)) => {
            // an unknown room or a missing rooms file: roomctl's own JSON, as a receipt
            let receipt = pyjson::loads(&str_of(&text))
                .unwrap_or_else(|_| obj(vec![("ok", Value::Bool(false)), ("error", s(&text))]));
            (receipt, 2)
        }
        Err(Fail::Py(e)) => (
            obj(vec![("ok", Value::Bool(false)), ("error", s(&e.named()))]),
            3,
        ),
    };
    if matches!(opts.verb.as_str(), "start" | "stop") {
        if let Err(e) = crate::write_receipt(&receipt) {
            eprintln!("roomctl ambience: receipt not written: {}", describe(&e));
        }
    }
    Outcome {
        code,
        stdout: printed(&receipt, code),
        stderr: Vec::new(),
    }
}

fn describe(e: &Fail) -> String {
    match e {
        Fail::Py(p) => p.named(),
        Fail::Exit(text) => text.clone(),
    }
}

fn refusal(error: &str) -> Value {
    obj(vec![("ok", Value::Bool(false)), ("error", s(error))])
}

fn number(v: &Value) -> Option<f64> {
    py_float_of(v).ok().filter(|x| x.is_finite())
}

/// `x` rounded, within `lo..=hi`.
fn whole(x: f64, lo: i64, hi: i64) -> i64 {
    (x.round() as i64).clamp(lo, hi)
}

/// A play's settings, checked: `Err` is the refusal receipt.
struct Request {
    room: String,
    target: Value,
    driver: String,
    sound: &'static sound::SoundInfo,
    duration_ms: u64,
    fade_s: u64,
    volume: i64,
    rate: u32,
}

/// The ambience volume: `--volume` (0..=100, refused over the room row's `max_volume`), else the row's
/// `ambience_volume` / `volume` or [`DEFAULT_VOLUME`], clamped at that ceiling.
pub(crate) fn ambience_volume(
    room: &str,
    row: &Value,
    target: &Value,
    asked: Option<&str>,
) -> Result<i64, Value> {
    let max = crate::clip_volume::max_volume(row);
    match asked {
        Some(v) => match v.trim().parse::<i64>() {
            Ok(n) if (0..=100).contains(&n) && n > max => {
                Err(crate::clip_volume::over_ceiling(room, n, max))
            }
            Ok(n) if (0..=100).contains(&n) => Ok(n),
            _ => Err(refusal("--volume must be 0 to 100")),
        },
        None => Ok(["ambience_volume", "volume"]
            .iter()
            .find_map(|k| {
                target
                    .get(k)
                    .and_then(number)
                    .or_else(|| row.get(k).and_then(number))
            })
            .map_or(DEFAULT_VOLUME, |v| whole(v, 0, 100))
            .min(max)),
    }
}

pub(crate) fn ambience_preset(
    row: &Value,
    target: &Value,
    asked: Option<&str>,
) -> Result<Option<&'static str>, Value> {
    let raw = asked.map(str::to_string).or_else(|| {
        target
            .get("ambience_preset")
            .or_else(|| row.get("ambience_preset"))
            .map(py_str)
    });
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(p) if p.eq_ignore_ascii_case(SLEEP_PRESET) => Ok(Some(SLEEP_PRESET)),
        Some(other) => Err(refusal(&format!(
            "unknown preset {other:?}: {SLEEP_PRESET}"
        ))),
    }
}

pub(crate) fn ambience_minutes(
    row: &Value,
    target: &Value,
    asked: Option<&str>,
    preset: Option<&str>,
) -> Result<f64, Value> {
    let valid = |m: f64| m.is_finite() && m > 0.0 && m <= MAX_MINUTES;
    if let Some(m) = asked {
        return m
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| valid(*v))
            .ok_or_else(|| {
                refusal(&format!(
                    "--minutes must be a number above 0 and at most {MAX_MINUTES}"
                ))
            });
    }
    if let Some(m) = target
        .get("ambience_minutes")
        .and_then(number)
        .or_else(|| row.get("ambience_minutes").and_then(number))
        .filter(|v| valid(*v))
    {
        return Ok(m);
    }
    if preset == Some(SLEEP_PRESET) {
        return Ok(SLEEP_DEFAULT_MINUTES);
    }
    Err(refusal(&format!(
        "--minutes must be a number above 0 and at most {MAX_MINUTES}"
    )))
}

pub(crate) fn ambience_fade_s(
    row: &Value,
    target: &Value,
    asked: Option<&str>,
    preset: Option<&str>,
    duration_ms: u64,
) -> Result<u64, Value> {
    let fade = match asked {
        Some(f) => match f.trim().parse::<u64>() {
            Ok(v) if v <= MAX_FADE_S => v,
            _ => {
                return Err(refusal(&format!(
                    "--fade-s must be whole seconds, 0 to {MAX_FADE_S}"
                )))
            }
        },
        None if preset == Some(SLEEP_PRESET) => SLEEP_FADE_S,
        None => target
            .get("ambience_fade_s")
            .and_then(number)
            .or_else(|| row.get("ambience_fade_s").and_then(number))
            .map_or(DEFAULT_FADE_S, |v| {
                u64::try_from(whole(v, 0, MAX_FADE_S as i64)).unwrap_or(DEFAULT_FADE_S)
            }),
    };
    Ok(fade.min(duration_ms / 2_000))
}

fn check(rooms: &Value, opts: &Opts) -> Result<Result<Request, Value>, Fail> {
    let Some(room_name) = opts.room.as_deref().filter(|r| !r.trim().is_empty()) else {
        return Ok(Err(refusal("start needs --room")));
    };
    let (room, row) = crate::resolve_room(rooms, room_name)?;
    let target = match player::ambience_target(&row) {
        Ok(t) => t,
        Err(words) => {
            let mut out = refusal(&format!("{room}: {words}"));
            set(&mut out, "room", s(&room));
            set(
                &mut out,
                "driver",
                get(&row, "driver")?.unwrap_or(Value::Null),
            );
            return Ok(Err(out));
        }
    };
    let Some(sound) = opts.sound.as_deref().and_then(sound::lookup) else {
        let mut out = refusal(&format!(
            "unknown sound {:?}",
            opts.sound.clone().unwrap_or_default()
        ));
        set(
            &mut out,
            "sounds",
            Value::List(sound::SOUNDS.iter().map(|x| s(x.name)).collect()),
        );
        return Ok(Err(out));
    };
    let preset = match ambience_preset(&row, &target, opts.preset.as_deref()) {
        Ok(p) => p,
        Err(refused) => return Ok(Err(refused)),
    };
    let minutes = match ambience_minutes(&row, &target, opts.minutes.as_deref(), preset) {
        Ok(m) => m,
        Err(refused) => return Ok(Err(refused)),
    };
    let duration_ms = u64::try_from(whole(minutes * 60_000.0, 1_000, i64::MAX)).unwrap_or(1_000);
    let fade_s = match ambience_fade_s(&row, &target, opts.fade_s.as_deref(), preset, duration_ms) {
        Ok(f) => f,
        Err(refused) => return Ok(Err(refused)),
    };
    let volume = match ambience_volume(&room, &row, &target, opts.volume.as_deref()) {
        Ok(v) => v,
        Err(refused) => return Ok(Err(refused)),
    };
    let tts_rate = index(rooms, "tts")
        .ok()
        .and_then(|t| t.get("wav_rate").and_then(number));
    let rate = target
        .get("wav_rate")
        .and_then(number)
        .or(tts_rate)
        .map_or(48_000, |r| whole(r, 8_000, 48_000));
    let driver = get(&target, "driver")?.map_or_else(|| "ha".to_string(), |d| py_str(&d));
    Ok(Ok(Request {
        room,
        target,
        driver,
        sound,
        duration_ms,
        fade_s,
        volume,
        rate: u32::try_from(rate).unwrap_or(48_000),
    }))
}

fn start(book: &Book, opts: &Opts) -> Result<(Value, i32), Fail> {
    let rooms = crate::load_rooms()?;
    let req = match check(&rooms, opts)? {
        Ok(r) => r,
        Err(refused) => return Ok((refused, 2)),
    };
    let now = wall_ms();
    book.prune(now);
    // one sound per room: whatever plays there now gives way
    let replaced: Vec<Play> = active(book, now)
        .into_iter()
        .filter(|p| p.room == req.room)
        .collect();
    for old in &replaced {
        if let Err(e) = book.ask_stop_with(&old.id, "replaced") {
            eprintln!("roomctl ambience: could not stop {}: {e}", old.id);
        }
    }
    let replaced = settle_all(book, replaced);
    let mut play = Play {
        id: format!("amb-{}", crate::token_hex(6)?),
        room: req.room.clone(),
        sound: req.sound.name.to_string(),
        driver: req.driver.clone(),
        target: req.target.clone(),
        duration_ms: req.duration_ms,
        fade_s: req.fade_s,
        volume: req.volume,
        rate: req.rate,
        created_at_ms: now,
        started_at_ms: None,
        ends_at_ms: None,
        state: State::Starting,
        pid: None,
        heartbeat_ms: Some(now),
        settled_at_ms: None,
        error: None,
        stop_reason: None,
        handed_over: false,
    };
    book.write(&play)
        .map_err(|e| Fail::Py(crate::net::PyErr::new("OSError", e.to_string())))?;
    if let Err(e) = spawn_serve(&play.id) {
        play.error = Some(format!("could not start the timer process: {e}"));
        play.settle(State::Failed, wall_ms());
        if let Err(e) = book.write(&play) {
            eprintln!("roomctl ambience: could not write {}: {e}", play.id);
        }
        return Ok((start_receipt(&play, &replaced), 3));
    }
    let wait = opts
        .wait_s
        .as_deref()
        .and_then(|w| w.parse::<f64>().ok())
        .filter(|w| w.is_finite() && *w >= 0.0)
        .unwrap_or(DEFAULT_WAIT_S);
    let deadline = Instant::now() + Duration::from_secs_f64(wait.min(120.0));
    loop {
        if let Some(now_play) = book.read(&play.id) {
            play = now_play;
        }
        let observed = play.observed_state(wall_ms(), store::process_alive);
        if observed != State::Starting || Instant::now() >= deadline {
            if observed == State::Lost && play.state.active() {
                play.settle(State::Lost, wall_ms());
                if let Err(e) = book.write(&play) {
                    eprintln!("roomctl ambience: could not write {}: {e}", play.id);
                }
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let code = match play.state {
        State::Playing => 0,
        State::Starting => 1,
        _ => 3,
    };
    Ok((start_receipt(&play, &replaced), code))
}

fn spawn_serve(id: &str) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    if !store::valid_id(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid ambience id",
        ));
    }
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .args(["ambience", "serve", "--id", id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // its own process group: launchd stopping the gateway's group (a restart) does not reach the timer
        .process_group(0)
        .spawn()
        .map(drop)
}

fn serve_cmd(book: &Book, opts: &Opts) -> Outcome {
    let done = |code: i32, err: &str| Outcome {
        code,
        stdout: Vec::new(),
        stderr: err.as_bytes().to_vec(),
    };
    let Some(id) = opts.id.as_deref().filter(|id| store::valid_id(id)) else {
        return done(2, "roomctl ambience serve: valid --id is required\n");
    };
    let rooms = match crate::load_rooms() {
        Ok(r) => r,
        Err(e) => {
            if let Some(mut play) = book.read(id) {
                play.error = Some(format!("the rooms file: {}", describe(&e)));
                play.settle(State::Failed, wall_ms());
                if let Err(e) = book.write(&play) {
                    eprintln!("roomctl ambience: could not write {id}: {e}");
                }
            }
            return done(2, "roomctl ambience serve: the rooms file did not load\n");
        }
    };
    let cfg = index(&rooms, "url_server").unwrap_or_else(|_| Value::Dict(Vec::new()));
    let text = |key: &str| cfg.get(key).map(py_str);
    let bind = text("bind").unwrap_or_else(|| "0.0.0.0".to_string());
    let advertise = text("advertise").unwrap_or_else(|| bind.clone());
    let port = cfg
        .get("ambience_port")
        .and_then(number)
        .map_or(0, |p| whole(p, 0, 65_535));
    let port = u16::try_from(port).unwrap_or(0);
    match crate::token_urlsafe(16) {
        Ok(token) => done(serve::serve(book, id, &bind, &advertise, port, &token), ""),
        Err(e) => done(1, &format!("roomctl ambience serve: {}\n", e.msg)),
    }
}

/// Active plays as a reader sees them; one whose process is gone is settled as `lost` on the way.
fn active(book: &Book, now: u64) -> Vec<Play> {
    reconcile(book, now)
        .into_iter()
        .filter(|p| p.state.active())
        .collect()
}

/// Every record, a gone process's active play settled as `lost`.
fn reconcile(book: &Book, now: u64) -> Vec<Play> {
    book.all()
        .into_iter()
        .map(|mut p| {
            if p.state.active() && p.observed_state(now, store::process_alive) == State::Lost {
                p.error = Some("the timer process is gone".to_string());
                p.settle(State::Lost, now);
                if let Err(e) = book.write(&p) {
                    eprintln!("roomctl ambience: could not write {}: {e}", p.id);
                }
            }
            p
        })
        .collect()
}

/// Wait (bounded) for each play to settle; the plays as they ended up.
fn settle_all(book: &Book, plays: Vec<Play>) -> Vec<Play> {
    let deadline = Instant::now() + STOP_WAIT;
    plays
        .into_iter()
        .map(|mut p| {
            while Instant::now() < deadline {
                match book.read(&p.id) {
                    Some(now) if !now.state.active() => return now,
                    Some(now) => p = now,
                    None => return p,
                }
                if p.observed_state(wall_ms(), store::process_alive) == State::Lost {
                    p.error = Some("the timer process is gone".to_string());
                    p.settle(State::Lost, wall_ms());
                    if let Err(e) = book.write(&p) {
                        eprintln!("roomctl ambience: could not write {}: {e}", p.id);
                    }
                    return p;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            p
        })
        .collect()
}

fn selected(play: &Play, opts: &Opts, rooms: Option<&Value>) -> bool {
    let room_ok = opts.room.as_deref().is_none_or(|r| {
        let wanted = rooms
            .and_then(|rooms| crate::resolve_room(rooms, r).ok())
            .map_or_else(
                || r.trim().to_lowercase().replace([' ', '_'], "-"),
                |(k, _)| k,
            );
        play.room == wanted
    });
    let sound_ok = opts
        .sound
        .as_deref()
        .is_none_or(|x| sound::lookup(x).is_some_and(|info| info.name == play.sound));
    room_ok && sound_ok
}

fn stop(book: &Book, opts: &Opts) -> Result<(Value, i32), Fail> {
    let rooms = crate::load_rooms().ok();
    let now = wall_ms();
    let targets: Vec<Play> = active(book, now)
        .into_iter()
        .filter(|p| selected(p, opts, rooms.as_ref()))
        .collect();
    for play in &targets {
        book.ask_stop(&play.id)
            .map_err(|e| Fail::Py(crate::net::PyErr::new("OSError", e.to_string())))?;
    }
    let settled = settle_all(book, targets);
    let rows: Vec<Value> = settled.iter().map(|p| row(p, wall_ms())).collect();
    let spoken = if settled.is_empty() {
        "No ambience is playing.".to_string()
    } else {
        settled
            .iter()
            .map(|p| match p.state {
                State::Lost => format!(
                    "The {} in {} had already stopped: its timer was lost.",
                    spoken_sound(&p.sound),
                    spoken_room(&p.room)
                ),
                State::Stopping => format!(
                    "Stopping the {} in {}.",
                    spoken_sound(&p.sound),
                    spoken_room(&p.room)
                ),
                _ => format!(
                    "Stopped the {} in {}.",
                    spoken_sound(&p.sound),
                    spoken_room(&p.room)
                ),
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    Ok((
        obj(vec![
            ("ok", Value::Bool(true)),
            ("command", s("ambience stop")),
            ("stopped", Value::List(rows)),
            ("spoken", s(&spoken)),
        ]),
        0,
    ))
}

fn status(book: &Book, opts: &Opts) -> Value {
    let rooms = crate::load_rooms().ok();
    let now = wall_ms();
    book.prune(now);
    let plays: Vec<Play> = reconcile(book, now)
        .into_iter()
        .filter(|p| selected(p, opts, rooms.as_ref()))
        .collect();
    let (running, settled): (Vec<Play>, Vec<Play>) =
        plays.into_iter().partition(|p| p.state.active());
    let mut rows: Vec<Value> = running.iter().map(|p| row(p, now)).collect();
    rows.extend(
        settled
            .iter()
            .take(store::KEEP_SETTLED_ROWS)
            .map(|p| row(p, now)),
    );
    obj(vec![
        ("ok", Value::Bool(true)),
        ("command", s("ambience status")),
        ("observed_at_ms", Value::Int(now.to_string())),
        (
            "playing",
            Value::int(i64::try_from(running.len()).unwrap_or(0)),
        ),
        ("plays", Value::List(rows)),
        ("spoken", s(&status_line(&running, settled.first(), now))),
    ])
}

fn sounds() -> Value {
    let rows = sound::SOUNDS
        .iter()
        .map(|x| {
            obj(vec![
                ("name", s(x.name)),
                ("label", s(x.label)),
                ("source", s(x.source)),
                ("license", s(x.license)),
            ])
        })
        .collect();
    obj(vec![
        ("ok", Value::Bool(true)),
        ("command", s("ambience sounds")),
        ("sounds", Value::List(rows)),
    ])
}

fn opt_ms(v: Option<u64>) -> Value {
    v.map_or(Value::Null, |n| Value::Int(n.to_string()))
}

/// One play as `status` and `stop` print it: never its target, its URL or its process.
fn row(p: &Play, now: u64) -> Value {
    let label = sound::lookup(&p.sound).map_or(p.sound.as_str(), |x| x.label);
    obj(vec![
        ("id", s(&p.id)),
        ("room", s(&p.room)),
        ("sound", s(&p.sound)),
        ("label", s(label)),
        ("state", s(p.state.as_str())),
        ("driver", s(&p.driver)),
        ("minutes", Value::Float(minutes_of(p.duration_ms))),
        (
            "duration_s",
            Value::Int((p.duration_ms / 1_000).to_string()),
        ),
        ("fade_s", Value::Int(p.fade_s.to_string())),
        ("volume", Value::int(p.volume)),
        ("created_at_ms", Value::Int(p.created_at_ms.to_string())),
        ("started_at_ms", opt_ms(p.started_at_ms)),
        ("ends_at_ms", opt_ms(p.ends_at_ms)),
        (
            "remaining_s",
            if p.state.active() {
                opt_ms(p.remaining_s(now))
            } else {
                Value::Null
            },
        ),
        ("settled_at_ms", opt_ms(p.settled_at_ms)),
        (
            "stop_reason",
            p.stop_reason.as_deref().map_or(Value::Null, s),
        ),
        ("handed_over", Value::Bool(p.handed_over)),
        ("error", p.error.as_deref().map_or(Value::Null, s)),
    ])
}

fn minutes_of(ms: u64) -> f64 {
    f64::from(u32::try_from(ms / 100).unwrap_or(u32::MAX)) / 600.0
}

fn start_receipt(play: &Play, replaced: &[Play]) -> Value {
    let mut out = obj(vec![
        ("ok", Value::Bool(play.state == State::Playing)),
        ("command", s("ambience start")),
    ]);
    if let Value::Dict(items) = row(play, wall_ms()) {
        if let Value::Dict(out_items) = &mut out {
            out_items.extend(items);
        }
    }
    let ack = play.started_at_ms.map_or(Value::Null, |at| {
        obj(vec![
            ("source", s("measured")),
            ("detail", s("stream_fetch")),
            (
                "ms",
                Value::Int(at.saturating_sub(play.created_at_ms).to_string()),
            ),
        ])
    });
    set(&mut out, "ack", ack);
    set(
        &mut out,
        "replaced",
        Value::List(replaced.iter().map(|p| s(&p.sound)).collect()),
    );
    let spoken = match play.state {
        State::Playing => start_line(play),
        State::Starting => format!(
            "Starting the {} in {}; the speaker has not begun playing it yet.",
            spoken_sound(&play.sound),
            spoken_room(&play.room)
        ),
        _ => format!(
            "The {} in {} did not start: {}.",
            spoken_sound(&play.sound),
            spoken_room(&play.room),
            play.error.as_deref().unwrap_or("the player failed")
        ),
    };
    set(&mut out, "spoken", s(&spoken));
    if play.state != State::Playing {
        let error = match play.state {
            State::Starting => "the player has not fetched the stream yet".to_string(),
            _ => play
                .error
                .clone()
                .unwrap_or_else(|| "the player failed".to_string()),
        };
        set(&mut out, "error", s(&error));
    }
    out
}

// ---------------------------------------------------------------- the spoken lines (room names, sounds, durations)

/// "guest-bedroom" as "the guest bedroom".
pub fn spoken_room(room: &str) -> String {
    format!("the {}", room.replace(['-', '_'], " "))
}

pub fn spoken_sound(sound: &str) -> &str {
    sound::lookup(sound).map_or(sound, |x| x.spoken)
}

/// A duration as a sentence says it: "40 minutes", "1 hour 30 minutes", "45 seconds".
pub fn spoken_duration(seconds: u64) -> String {
    let plural = |n: u64, one: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {one}s")
        }
    };
    if seconds < 60 {
        return plural(seconds, "second");
    }
    let minutes = (seconds / 60).saturating_add(u64::from(seconds % 60 >= 30));
    let (hours, rest) = (minutes / 60, minutes % 60);
    match (hours, rest) {
        (0, m) => plural(m, "minute"),
        (h, 0) => plural(h, "hour"),
        (h, m) => format!("{} {}", plural(h, "hour"), plural(m, "minute")),
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |c| {
        c.to_uppercase().collect::<String>() + chars.as_str()
    })
}

pub fn start_line(play: &Play) -> String {
    let fade = if play.fade_s > 0 {
        format!(
            ", fading out over the last {}",
            spoken_duration(play.fade_s)
        )
    } else {
        String::new()
    };
    format!(
        "{} in {} for {}{fade}.",
        capitalised(spoken_sound(&play.sound)),
        spoken_room(&play.room),
        spoken_duration(play.duration_ms.div_ceil(1_000))
    )
}

/// "Rain in the guest bedroom: 23 minutes left." for each running play, else the last play's end when it ended
/// badly, else "No ambience is playing."
pub fn status_line(running: &[Play], last: Option<&Play>, now: u64) -> String {
    if running.is_empty() {
        let recent = last.filter(|p| {
            p.settled_at_ms
                .is_some_and(|at| now.saturating_sub(at) < 60 * 60 * 1_000)
        });
        return match recent.map(|p| (p.state, p)) {
            Some((State::Lost, p)) => format!(
                "Nothing is playing. The {} in {} stopped early: its timer was lost.",
                spoken_sound(&p.sound),
                spoken_room(&p.room)
            ),
            Some((State::Interrupted, p)) => format!(
                "Nothing is playing. The {} in {} was interrupted: the player stopped it.",
                spoken_sound(&p.sound),
                spoken_room(&p.room)
            ),
            Some((State::Failed, p)) => format!(
                "Nothing is playing. The {} in {} did not start.",
                spoken_sound(&p.sound),
                spoken_room(&p.room)
            ),
            _ => "No ambience is playing.".to_string(),
        };
    }
    running
        .iter()
        .map(|p| {
            let what = format!(
                "{} in {}",
                capitalised(spoken_sound(&p.sound)),
                spoken_room(&p.room)
            );
            match (p.state, p.remaining_s(now)) {
                (State::Starting, _) => format!("{what}: starting."),
                (State::Stopping, _) => format!("{what}: fading out now."),
                (_, Some(left)) if left <= p.fade_s => format!("{what}: fading out now."),
                (_, Some(left)) if left < 60 => format!("{what}: less than a minute left."),
                (_, Some(left)) => format!("{what}: {} left.", spoken_duration(left)),
                (_, None) => format!("{what}: playing."),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
