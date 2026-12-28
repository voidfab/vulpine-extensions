//! `homectl ring-snapshot`, the Admin's refresh for the Ring devices.
//!
//! A Ring device is never opened live: its frame is the last snapshot ring-mqtt published, cached by the
//! Ring thread of `homectl run`. ring-mqtt (5.9.3, devices/camera.js) gives every camera a `take_snapshot` button: a
//! `PRESS` on `<prefix>/<location>/camera/<device>/take_snapshot/command` makes it fetch a new snapshot and publish it
//! as `{"type": "on-demand"}`, which the running Ring thread stores like an event's (it refuses a second press inside
//! 10 s). This command connects with the Ring block's broker credentials under its own client id, presses each mapped
//! camera once (QoS 0), then waits up to `wait_s` for each camera's cached frame to be received after the press:
//!
//!   {"ok": true, "pressed": 2, "fresh": ["front-door"], "stale": ["back-gate"], "same": [], "ms": 4120}
//!
//! `same` names the stale cameras that did answer, with the picture they had already sent ([`store`]).
//!
//! A press gets no answer at QoS 0, so a broker that refuses the publish shows only as `stale`. Nothing is spoken:
//! the Ring announcements admit motion snapshots only.
//!
//! The Ring thread keeps an [`ON_DEMAND`] snapshot whatever the map's `event_types` lists: a map that
//! lists only `["motion", "ding"]` must not drop the refresh's own snapshot as "not an event". `event_types` says which events are stored and announced; the refresh's snapshot is asked for.
//!
//! ring-mqtt asks Ring for a snapshot up to three times, 20 s each, and a camera with a nearly empty battery may answer
//! late or never. The press may wait as long as ring-mqtt tries
//! ([`RING_MQTT_SNAPSHOT_TRIES_S`]), the Ring thread keeps the battery level ring-mqtt reports for each camera, with
//! its time, in a record of its own that the prune keeps ([`note_battery`], [`BATTERY_FILE`]: a camera whose battery
//! is empty sends no pictures, so a level kept with its picture was pruned with it), and the receipt names the
//! cameras that sent nothing while their battery was recently reported low:
//!
//!   {"ok": true, "pressed": 1, "fresh": [], "stale": ["front-door"], "same": [], "low_battery": {"front-door": 3}, …}

use super::*;
use crate::cmds::Args;

/// The `type` ring-mqtt gives the snapshot a `take_snapshot` press asked for.
pub const ON_DEMAND: &str = "on-demand";

/// How long ring-mqtt (5.9.3) tries for one on-demand snapshot: three requests of 20 s each with a
/// second between them, then "Failed to retrieve updated on-demand snapshot after three attempts, aborting" in
/// its log.
pub const RING_MQTT_SNAPSHOT_TRIES_S: u64 = 62;

/// The longest a press may wait for its snapshots: ring-mqtt's tries and a little more.
pub const MAX_WAIT_S: f64 = 70.0;

/// A battery level at or under this is low enough to name when its camera sent no new picture (Ring wakes a
/// battery camera for a snapshot, and one near empty often does not answer).
pub const LOW_BATTERY: i64 = 20;

/// The Ring thread's record of each camera's last battery report, `{subject: {"level": 3, "at": <unix s>}}`, in the
/// frames folder (a dot name: never a picture, and the prune keeps it).
pub const BATTERY_FILE: &str = ".batteries.json";

/// A level older than this says nothing about the camera now (ring-mqtt reports a battery camera's every few minutes).
pub const BATTERY_FRESH_S: f64 = 3600.0;

/// The battery record in `dir`; an empty one when there is none or it does not read.
fn batteries(dir: &str) -> Value {
    crate::home::read_text(&format!("{dir}/{BATTERY_FILE}"))
        .ok()
        .and_then(|text| py::loads(&text).ok())
        .filter(|levels| matches!(levels, Value::Dict(_)))
        .unwrap_or_else(|| dict(Vec::new()))
}

/// How long a press waits for `wait_s`: never less than nothing, never more than [`MAX_WAIT_S`].
pub fn wait_bound(wait_s: f64) -> std::time::Duration {
    // A NaN or infinite wait would make from_secs_f64 panic; take ten seconds (origin's rule) instead.
    let wait_s = if wait_s.is_finite() { wait_s } else { 10.0 };
    std::time::Duration::from_secs_f64(wait_s.clamp(0.0, MAX_WAIT_S))
}

/// One camera's press: its subject and the command topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    pub subject: String,
    pub topic: String,
}

/// The presses for the Ring block's mapped cameras (`only`: those subjects, when not empty). A block without a
/// `location` is refused (`no_location`): a press cannot be published to the subscription's `+`.
pub fn presses(block: &Value, only: &[String]) -> Result<Vec<Press>, PyErr> {
    let prefix = text(&py::get_or(block, "topic_prefix", s("ring"))?);
    let Some(location) = get(block, "location")?.filter(|v| v.truthy()).map(text) else {
        return Err(PyErr::new("ValueError", "no_location"));
    };
    if !crate::guard::safe_mqtt_prefix(&prefix) || !crate::guard::safe_mqtt_segment(&location) {
        return Err(PyErr::new("ValueError", "invalid_topic"));
    }
    let mut out = Vec::new();
    for (device, spec) in py::items(&or_dict(get(block, "cameras")?))? {
        let device = lossy(&device);
        let subject = py::text_or_empty(get(&or_dict(Some(&spec)), "subject")?);
        if !is_ring_device(&device) || !is_ring_subject(&subject) {
            continue;
        }
        if !only.is_empty() && !only.contains(&subject) {
            continue;
        }
        out.push(Press {
            topic: format!("{prefix}/{location}/camera/{device}/take_snapshot/command"),
            subject,
        });
    }
    Ok(out)
}

/// A number `subject`'s cached frame carries under `key` (unix seconds), from the Ring thread's `<subject>.json`.
fn stamp(dir: &str, subject: &str, key: &str) -> Option<f64> {
    if !is_ring_subject(subject) {
        return None;
    }
    let text = crate::home::read_text(&format!("{dir}/{subject}.json")).ok()?;
    match py::loads(&text).ok()?.get(key) {
        Some(v @ (Value::Int(_) | Value::Float(_))) => {
            Some(py::as_f64(v)).filter(|x| x.is_finite())
        }
        _ => None,
    }
}

/// What a press's cameras have answered: a new picture (`fresh`), the picture they had already sent (`same`), or
/// nothing yet (`waiting`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Answered {
    pub fresh: Vec<String>,
    pub same: Vec<String>,
    pub waiting: Vec<String>,
}

/// Sorts `subjects` by what the Ring thread has stored since `pressed_at`: a frame received at or after it is
/// fresh; a cached frame marked `same_at` at or after it was sent again unchanged ([`store`]).
pub fn answered(dir: &str, subjects: &[String], pressed_at: f64) -> Answered {
    let since = |subject: &str, key: &str| {
        stamp(dir, subject, key).is_some_and(|at| at >= pressed_at.trunc())
    };
    let mut out = Answered::default();
    for subject in subjects {
        if since(subject, "received_at") {
            out.fresh.push(subject.clone());
        } else if since(subject, "same_at") {
            out.same.push(subject.clone());
        } else {
            out.waiting.push(subject.clone());
        }
    }
    out
}

/// Splits `subjects` into those whose cached frame arrived at or after `pressed_at` and those whose did not.
pub fn fresh_and_stale(
    dir: &str,
    subjects: &[String],
    pressed_at: f64,
) -> (Vec<String>, Vec<String>) {
    let Answered {
        fresh,
        mut same,
        waiting,
    } = answered(dir, subjects, pressed_at);
    same.extend(waiting);
    (fresh, same)
}

/// The cameras among `subjects` whose last battery level ring-mqtt reported ([`note_battery`]) is at or
/// under [`LOW_BATTERY`] and no older than [`BATTERY_FRESH_S`], with that level.
pub fn low_battery(dir: &str, subjects: &[String]) -> Vec<(String, i64)> {
    let (levels, at) = (batteries(dir), now());
    let number = |v: Option<&Value>| match v {
        Some(v @ (Value::Int(_) | Value::Float(_))) => Some(py::as_f64(v)),
        _ => None,
    };
    subjects
        .iter()
        .filter_map(|subject| {
            let kept = levels.get(subject.as_str())?;
            let (level, when) = (number(kept.get("level"))?, number(kept.get("at"))?);
            (level.is_finite()
                && when.is_finite()
                && (0.0..=100.0).contains(&level)
                && at - when <= BATTERY_FRESH_S
                && level <= LOW_BATTERY as f64)
                .then(|| (subject.clone(), level.round() as i64))
        })
        .collect()
}

/// One battery report from ring-mqtt (`<prefix>/<location>/camera/<device>/battery/attributes`,
/// `{"batteryLevel": 3, ...}`) for a mapped camera, kept with its time in [`BATTERY_FILE`], whether or not the camera
/// has a picture. False for any other message.
pub(super) fn note_battery(
    frames: &RingFrames,
    topic: &str,
    payload: &[u8],
) -> Result<bool, PyErr> {
    let parts: Vec<&str> = topic.split('/').collect();
    if parts.len() != 6
        || parts[0] != frames.prefix
        || parts[2] != "camera"
        || parts[4] != "battery"
        || parts[5] != "attributes"
        || frames.location.as_deref().is_some_and(|l| parts[1] != l)
    {
        return Ok(false);
    }
    let Some(subject) = frames
        .subjects
        .iter()
        .find(|(device, _)| device == parts[3])
        .map(|(_, subject)| subject.clone())
    else {
        return Ok(false);
    };
    let Some(level) = pyjson::decode_utf8(payload)
        .ok()
        .and_then(|text| pyjson::loads(&text).ok())
        .and_then(|attributes| match attributes.get("batteryLevel") {
            Some(v @ (Value::Int(_) | Value::Float(_))) => Some(py::as_f64(v)),
            _ => None,
        })
        .filter(|level| (0.0..=100.0).contains(level))
    else {
        return Ok(false);
    };
    crate::guard::prepare_dir_0700(&frames.dir)
        .map_err(|e| crate::net::file_err(&e, &frames.dir))?;
    let mut levels = batteries(&frames.dir);
    let now_s = (frames.now)();
    let at_i64 = if now_s.is_finite() {
        now_s.trunc() as i64
    } else {
        0
    };
    let kept = dict(vec![
        ("level", py::int(level.round() as i64)),
        ("at", py::int(at_i64)),
    ]);
    py::set(&mut levels, &subject, kept);
    frames.atomic(BATTERY_FILE, crate::dumps(&levels, None).as_bytes())?;
    Ok(true)
}

/// Stores one snapshot the Ring thread admitted. Ring's cloud can answer a press with the
/// picture it already sent (found live: the bytes of a motion snapshot 153 s old, stamped as taken now). The same
/// bytes are the same picture, so the cache keeps its capture time and kind (the picture's age stays true) and
/// only notes `same_at`, which ends the press at once with the camera named `same`. Anything else is written.
pub(super) fn store(
    frames: &RingFrames,
    subject: &str,
    jpeg: &[u8],
    event: &str,
    stamp: i64,
) -> Result<Option<Value>, PyErr> {
    if !is_ring_subject(subject) {
        return Err(PyErr::new("ValueError", "invalid ring subject"));
    }
    let cached = crate::guard::read_regular_bounded(
        &format!("{}/{subject}.jpg", frames.dir),
        crate::guard::MAX_FILE_BYTES,
    )
    .ok();
    let meta = crate::home::read_text(&format!("{}/{subject}.json", frames.dir))
        .ok()
        .and_then(|text| py::loads(&text).ok())
        .filter(|meta| matches!(meta, Value::Dict(_)));
    match (cached, meta) {
        (Some(cached), Some(mut meta)) if event == ON_DEMAND && cached == jpeg => {
            let now_s = (frames.now)();
            let same_at = if now_s.is_finite() {
                now_s.trunc() as i64
            } else {
                0
            };
            py::set(&mut meta, "same_at", py::int(same_at));
            frames.atomic(
                &format!("{subject}.json"),
                crate::dumps(&meta, None).as_bytes(),
            )?;
            Ok(None)
        }
        _ => frames.write(subject, jpeg, event, stamp).map(Some),
    }
}

/// The command: press, wait, and the receipt.
pub fn ring_snapshot(
    block: &Value,
    env: &SourceEnv,
    only: &[String],
    wait_s: f64,
) -> Result<Value, PyErr> {
    let started = std::time::Instant::now();
    let presses = presses(block, only)?;
    let dir = match get(block, "frames_dir")?.filter(|v| v.truthy()) {
        Some(v) => crate::home::pure_path(&env.expand(&text(v))),
        None => crate::home::pure_path(&env.ring_frames_default),
    };
    let subjects: Vec<String> = presses.iter().map(|p| p.subject.clone()).collect();
    let pressed_at = now();
    if !presses.is_empty() {
        let mut client = connect(block, env, "vulpine-homectl-ring-snapshot")?;
        for press in &presses {
            client.send_message(&press.topic, b"PRESS")?;
        }
    }
    let deadline = std::time::Instant::now() + wait_bound(wait_s);
    let ended = loop {
        let ended = answered(&dir, &subjects, pressed_at);
        if ended.waiting.is_empty() || std::time::Instant::now() >= deadline {
            break ended;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    // A camera that sent its old picture again has no new one. It is stale, and `same` says which kind.
    let stale: Vec<String> = ended.same.iter().chain(&ended.waiting).cloned().collect();
    // Which of those that sent nothing ring-mqtt lately said were nearly out of battery (a camera that
    // answered with its old picture is awake).
    let low = low_battery(&dir, &ended.waiting);
    Ok(dict(vec![
        ("ok", Value::Bool(true)),
        ("pressed", py::int(presses.len() as i64)),
        ("fresh", py::list_s(&ended.fresh)),
        ("stale", py::list_s(&stale)),
        ("same", py::list_s(&ended.same)),
        (
            "low_battery",
            dict(
                low.iter()
                    .map(|(subject, level)| (subject.as_str(), py::int(*level)))
                    .collect(),
            ),
        ),
        ("ms", py::int(started.elapsed().as_millis() as i64)),
    ]))
}

/// `homectl ring-snapshot` (its parser is `cmds::RING_SNAPSHOT`): press each mapped Ring device's snapshot button and wait for the new frames. A map without an
/// enabled Ring block presses nothing (`pressed: 0`); a refused or unreachable broker is `ok: false` (exit 3).
pub fn cmd(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = crate::home::load_map(ctx, &args.map)?;
    let block = match home.get("ring").filter(|b| b.truthy()) {
        Some(block) if py::get_or(block, "enabled", Value::Bool(true))?.truthy() => block.clone(),
        _ => {
            crate::cmds::print_receipt(
                ctx,
                &dict(vec![
                    ("ok", Value::Bool(true)),
                    ("pressed", py::int(0)),
                    ("fresh", py::list_s::<String>(&[])),
                    ("stale", py::list_s::<String>(&[])),
                    ("same", py::list_s::<String>(&[])),
                    ("ms", py::int(0)),
                ]),
            )?;
            return Ok(0);
        }
    };
    let only: Vec<String> = args
        .str("subjects")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    let env = SourceEnv::from_ctx(ctx);
    let wait = args.ns.float("wait").unwrap_or(10.0);
    match ring_snapshot(&block, &env, &only, wait) {
        Ok(receipt) => {
            crate::cmds::print_receipt(ctx, &receipt)?;
            Ok(0)
        }
        Err(e)
            if e.is_permission()
                || e.is_oserror()
                || e.is_connection_error()
                || e.is_value_error() =>
        {
            let error = if e.is_permission() || e.is_value_error() {
                e.msg.clone()
            } else {
                e.named()
            };
            crate::cmds::print_receipt(
                ctx,
                &dict(vec![("ok", Value::Bool(false)), ("error", s(&error))]),
            )?;
            Ok(3)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(extra: &str) -> Value {
        py::loads(&pyjson::str_of(&format!(
            r#"{{"location": "loc-1", {extra} "cameras": {{"aabbccddeeff": {{"subject": "front-door"}},
                "112233445566": {{"subject": "back-gate"}}, "bad": {{"subject": "x"}}}}}}"#
        )))
        .unwrap()
    }

    #[test]
    fn each_mapped_camera_gets_one_press_on_its_take_snapshot_topic() {
        let all = presses(&block(""), &[]).unwrap();
        assert_eq!(
            all,
            vec![
                Press {
                    subject: "front-door".into(),
                    topic: "ring/loc-1/camera/aabbccddeeff/take_snapshot/command".into(),
                },
                Press {
                    subject: "back-gate".into(),
                    topic: "ring/loc-1/camera/112233445566/take_snapshot/command".into(),
                },
            ]
        );
        let one = presses(
            &block(r#""topic_prefix": "rm","#),
            &["back-gate".to_string()],
        )
        .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(
            one[0].topic,
            "rm/loc-1/camera/112233445566/take_snapshot/command"
        );
        let nowhere = py::loads(&pyjson::str_of(
            r#"{"cameras": {"aabbccddeeff": {"subject": "front-door"}}}"#,
        ))
        .unwrap();
        assert_eq!(presses(&nowhere, &[]).unwrap_err().msg, "no_location");
    }

    #[test]
    fn a_frame_received_after_the_press_is_fresh_and_an_older_one_stale() {
        let dir =
            std::env::temp_dir().join(format!("vulpine-home-ring-snapshot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.to_string_lossy().into_owned();
        std::fs::write(format!("{dir}/front-door.json"), r#"{"received_at": 1000}"#).unwrap();
        std::fs::write(format!("{dir}/back-gate.json"), r#"{"received_at": 990}"#).unwrap();
        let subjects = vec![
            "front-door".to_string(),
            "back-gate".to_string(),
            "garden".to_string(),
        ];
        let (fresh, stale) = fresh_and_stale(&dir, &subjects, 1000.6);
        assert_eq!(fresh, vec!["front-door".to_string()]);
        assert_eq!(stale, vec!["back-gate".to_string(), "garden".to_string()]);
        crate::best_effort::remove_dir_all(&dir);
    }

    /// With a map that lists
    /// `event_types: ["motion", "ding"]`, the refresh's own snapshot must still be kept (and a camera's interval
    /// snapshot still is not), so the press finds it fresh.
    #[test]
    fn the_refreshs_snapshot_is_kept_whatever_event_types_the_map_lists() {
        let dir =
            std::env::temp_dir().join(format!("vulpine-home-on-demand-{}", std::process::id()));
        crate::best_effort::remove_dir_all(&dir);
        let block = py::loads(&pyjson::str_of(&format!(
            r#"{{"frames_dir": "{}", "location": "loc", "event_types": ["motion", "ding"],
                "cameras": {{"0123456789ab": {{"subject": "front-door"}}}}}}"#,
            dir.display()
        )))
        .unwrap();
        let env = SourceEnv {
            env: Vec::new(),
            home: "/nonexistent".into(),
            mqtt_env_default: String::new(),
            ring_frames_default: String::new(),
        };
        fn at() -> f64 {
            1_791_244_800.0
        }
        let mut store = RingFrames::new(&block, &env, at).unwrap();
        let base = "ring/loc/camera/0123456789ab/snapshot";
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        store.handle(&format!("{base}/image"), &jpeg).unwrap();
        let kept = store
            .handle(
                &format!("{base}/attributes"),
                br#"{"timestamp": 1791244790, "type": "on-demand"}"#,
            )
            .unwrap()
            .expect("the refresh's own snapshot is kept");
        assert_eq!(kept.get("event"), Some(&s(ON_DEMAND)));
        let dir_text = dir.to_string_lossy().into_owned();
        let (fresh, stale) = fresh_and_stale(&dir_text, &["front-door".to_string()], at());
        assert_eq!(
            (fresh.len(), stale.len()),
            (1, 0),
            "the press finds it fresh"
        );
        store.handle(&format!("{base}/image"), &jpeg).unwrap();
        assert!(
            store
                .handle(
                    &format!("{base}/attributes"),
                    br#"{"timestamp": 1791244791, "type": "interval"}"#
                )
                .unwrap()
                .is_none(),
            "an interval snapshot is still not kept"
        );
        crate::best_effort::remove_dir_all(&dir);
    }

    /// Seen live: one of seven
    /// presses was answered with the very picture the camera had sent for a motion event 153 s earlier, stamped as
    /// taken now, so the picture would have said it was a second old. The same bytes are the same picture: the
    /// cache keeps its capture time and its kind, the press ends at once, and the camera is named `same` (and
    /// `stale`: it has no new picture). A snapshot with other bytes is a new picture.
    #[test]
    fn a_refreshs_snapshot_that_is_the_cached_picture_again_is_not_a_new_picture() {
        let dir = std::env::temp_dir().join(format!("vulpine-home-same-{}", std::process::id()));
        crate::best_effort::remove_dir_all(&dir);
        let block = py::loads(&pyjson::str_of(&format!(
            r#"{{"frames_dir": "{}", "location": "loc", "event_types": ["motion", "ding"],
                "cameras": {{"0123456789ab": {{"subject": "front-door"}}}}}}"#,
            dir.display()
        )))
        .unwrap();
        let env = SourceEnv {
            env: Vec::new(),
            home: "/nonexistent".into(),
            mqtt_env_default: String::new(),
            ring_frames_default: String::new(),
        };
        // The test's own clock: the motion snapshot arrives, and the press comes 153 s later.
        static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1_791_244_647);
        fn at() -> f64 {
            NOW.load(std::sync::atomic::Ordering::Relaxed) as f64
        }
        let mut store = RingFrames::new(&block, &env, at).unwrap();
        let base = "ring/loc/camera/0123456789ab/snapshot";
        let motion = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        store.handle(&format!("{base}/image"), &motion).unwrap();
        store
            .handle(
                &format!("{base}/attributes"),
                br#"{"timestamp": 1791244647, "type": "motion"}"#,
            )
            .unwrap()
            .expect("the motion snapshot is kept");
        let dir_text = dir.to_string_lossy().into_owned();
        let subjects = ["front-door".to_string()];

        // The press, answered with the motion picture's own bytes under a new stamp.
        NOW.store(1_791_244_800, std::sync::atomic::Ordering::Relaxed);
        store.handle(&format!("{base}/image"), &motion).unwrap();
        let again = store
            .handle(
                &format!("{base}/attributes"),
                br#"{"timestamp": 1791244800, "type": "on-demand"}"#,
            )
            .unwrap();
        assert!(again.is_none(), "the same picture is not stored as new");
        let meta = py::loads(&pyjson::str_of(
            &std::fs::read_to_string(dir.join("front-door.json")).unwrap(),
        ))
        .unwrap();
        assert_eq!(meta.get("event"), Some(&s("motion")), "its kind stays");
        assert_eq!(
            meta.get("timestamp"),
            Some(&py::int(1_791_244_647)),
            "and its capture time: the picture is 153 s old, not new"
        );
        let ended = answered(&dir_text, &subjects, at());
        assert_eq!(
            (ended.fresh.len(), ended.same.len(), ended.waiting.len()),
            (0, 1, 0),
            "the press has its answer at once, and it is not a new picture"
        );
        let later = answered(&dir_text, &subjects, at() + 10.0);
        assert_eq!(later.waiting.len(), 1, "a later press waits for its own");

        // A press answered with other bytes: a new picture.
        store
            .handle(&format!("{base}/image"), &[0xFF, 0xD8, 0xFF, 0xE0, 9, 9, 9])
            .unwrap();
        let fresh = store
            .handle(
                &format!("{base}/attributes"),
                br#"{"timestamp": 1791244800, "type": "on-demand"}"#,
            )
            .unwrap()
            .expect("a new picture is kept");
        assert_eq!(fresh.get("event"), Some(&s(ON_DEMAND)));
        let ended = answered(&dir_text, &subjects, at());
        assert_eq!((ended.fresh.len(), ended.same.len()), (1, 0));
        crate::best_effort::remove_dir_all(&dir);
    }

    /// A Ring block over `dir` with two mapped cameras, and the Ring thread's store over it on `clock`.
    fn battery_store(
        dir: &std::path::Path,
        clock: fn() -> f64,
        broker: Option<u16>,
    ) -> (Value, SourceEnv, RingFrames) {
        crate::best_effort::remove_dir_all(dir);
        let block = py::loads(&pyjson::str_of(&format!(
            r#"{{"frames_dir": "{}", "location": "loc", "event_types": ["motion", "ding"],
                "cameras": {{"0123456789ab": {{"subject": "front-door"}}, "112233445566": {{"subject": "back-gate"}}}}}}"#,
            dir.display()
        )))
        .unwrap();
        let env = SourceEnv {
            env: broker
                .map(|port| {
                    vec![
                        ("MQTT_HOST".into(), "127.0.0.1".into()),
                        ("MQTT_PORT".into(), port.to_string()),
                    ]
                })
                .unwrap_or_default(),
            home: "/nonexistent".into(),
            mqtt_env_default: "/nonexistent/mqtt.env".into(),
            ring_frames_default: String::new(),
        };
        let store = RingFrames::new(&block, &env, clock).unwrap();
        (block, env, store)
    }

    const FRONT_BATTERY: &str = "ring/loc/camera/0123456789ab/battery/attributes";
    const BACK_BATTERY: &str = "ring/loc/camera/112233445566/battery/attributes";

    /// A camera whose battery is nearly empty answers no press, so the receipt has to be able to say so. The Ring
    /// thread keeps the level ring-mqtt reports for each mapped camera, and nothing else.
    #[test]
    fn a_battery_report_of_a_mapped_camera_is_kept_and_anything_else_is_not() {
        let dir = std::env::temp_dir().join(format!("vulpine-home-battery-{}", std::process::id()));
        let (_, _, store) = battery_store(&dir, now, None);
        let dir_text = dir.to_string_lossy().into_owned();
        let subjects = ["front-door".to_string()];
        assert!(note_battery(
            &store,
            FRONT_BATTERY,
            br#"{"batteryLevel": 3, "batteryLife": 3}"#
        )
        .unwrap());
        assert_eq!(
            low_battery(&dir_text, &subjects),
            vec![("front-door".to_string(), 3)]
        );
        // Not a battery report of a mapped camera at this location, or not a level: nothing changes.
        for (topic, payload) in [
            (
                "ring/loc/camera/ffffffffffff/battery/attributes",
                &br#"{"batteryLevel": 90}"#[..],
            ),
            (
                "ring/elsewhere/camera/0123456789ab/battery/attributes",
                br#"{"batteryLevel": 90}"#,
            ),
            (FRONT_BATTERY, br#"{"batteryLevel": "low"}"#),
            (FRONT_BATTERY, br#"{"batteryLevel": 140}"#),
            (
                "ring/loc/camera/0123456789ab/info/state",
                br#"{"batteryLevel": 90}"#,
            ),
        ] {
            assert!(!note_battery(&store, topic, payload).unwrap(), "{topic}");
        }
        assert_eq!(
            low_battery(&dir_text, &subjects),
            vec![("front-door".to_string(), 3)]
        );
        // A camera with charge left is not named, nor one never reported.
        assert!(note_battery(&store, FRONT_BATTERY, br#"{"batteryLevel": 80}"#).unwrap());
        assert!(low_battery(&dir_text, &subjects).is_empty());
        assert!(low_battery(&dir_text, &["garden".to_string()]).is_empty());
        crate::best_effort::remove_dir_all(&dir);
    }

    /// A camera's picture record is removed by the week's prune, by the picture's own age, and a camera whose battery
    /// is empty sends no pictures: a level kept there would go exactly when it matters. The levels live in their own record the prune keeps.
    #[test]
    fn a_cameras_battery_is_kept_without_a_picture_and_outlives_the_prune() {
        let dir =
            std::env::temp_dir().join(format!("vulpine-home-battery-prune-{}", std::process::id()));
        let (_, _, mut store) = battery_store(&dir, now, None);
        let dir_text = dir.to_string_lossy().into_owned();
        let subjects = ["front-door".to_string()];
        assert!(
            note_battery(&store, FRONT_BATTERY, br#"{"batteryLevel": 3}"#).unwrap(),
            "a camera with no picture yet still has its level kept"
        );
        assert_eq!(
            low_battery(&dir_text, &subjects),
            vec![("front-door".to_string(), 3)]
        );
        // Its last picture is eight days old, and the prune removes it.
        let old = (now() - 8.0 * 86_400.0).trunc() as i64;
        let base = "ring/loc/camera/0123456789ab/snapshot";
        store
            .handle(&format!("{base}/image"), &[0xFF, 0xD8, 0xFF, 0xE0, 1])
            .unwrap();
        store
            .handle(
                &format!("{base}/attributes"),
                format!(r#"{{"timestamp": {old}, "type": "motion"}}"#).as_bytes(),
            )
            .unwrap()
            .expect("the motion snapshot is kept");
        assert!(
            store.prune() >= 2,
            "the week-old picture and its record are pruned"
        );
        assert!(!dir.join("front-door.jpg").exists());
        assert_eq!(
            low_battery(&dir_text, &subjects),
            vec![("front-door".to_string(), 3)],
            "the level outlives the picture"
        );
        assert!(note_battery(&store, FRONT_BATTERY, br#"{"batteryLevel": 2}"#).unwrap());
        assert_eq!(
            low_battery(&dir_text, &subjects),
            vec![("front-door".to_string(), 2)]
        );
        crate::best_effort::remove_dir_all(&dir);
    }

    /// A level is named only while it is recent. ring-mqtt reports a battery camera's level every few
    /// minutes; one older than [`BATTERY_FRESH_S`] (here, two months) says nothing about the camera now.
    #[test]
    fn a_battery_level_older_than_an_hour_is_not_named() {
        fn long_ago() -> f64 {
            1_791_244_800.0
        }
        let dir =
            std::env::temp_dir().join(format!("vulpine-home-battery-old-{}", std::process::id()));
        let (_, _, mut store) = battery_store(&dir, long_ago, None);
        let base = "ring/loc/camera/0123456789ab/snapshot";
        store
            .handle(&format!("{base}/image"), &[0xFF, 0xD8, 0xFF, 0xE0, 1])
            .unwrap();
        store
            .handle(
                &format!("{base}/attributes"),
                br#"{"timestamp": 1791244790, "type": "motion"}"#,
            )
            .unwrap();
        assert!(note_battery(&store, FRONT_BATTERY, br#"{"batteryLevel": 3}"#).unwrap());
        let dir_text = dir.to_string_lossy().into_owned();
        assert!(low_battery(&dir_text, &["front-door".to_string()]).is_empty());
        crate::best_effort::remove_dir_all(&dir);
    }

    /// `stale` holds the cameras that sent nothing and those that answered with the picture they had
    /// already sent (`same`). Only a camera that sent nothing is named for its battery: one that answered is awake.
    #[test]
    fn a_press_names_the_low_battery_only_of_cameras_that_sent_nothing() {
        let dir =
            std::env::temp_dir().join(format!("vulpine-home-battery-press-{}", std::process::id()));
        let (port, _seen) = crate::mqtt::tests::recording_broker();
        let (block, env, store) = battery_store(&dir, now, Some(port));
        assert!(note_battery(&store, FRONT_BATTERY, br#"{"batteryLevel": 3}"#).unwrap());
        assert!(note_battery(&store, BACK_BATTERY, br#"{"batteryLevel": 4}"#).unwrap());
        // front-door answers the press with the picture it had already sent; back-gate sends nothing.
        let later = (now() + 600.0).trunc() as i64;
        std::fs::write(
            dir.join("front-door.json"),
            format!(r#"{{"subject": "front-door", "timestamp": 1, "received_at": 1, "same_at": {later}, "battery": 3}}"#),
        )
        .unwrap();
        let receipt = ring_snapshot(&block, &env, &[], 0.0).unwrap();
        assert_eq!(
            receipt.get("same"),
            Some(&py::list_s(&["front-door".to_string()]))
        );
        assert_eq!(
            receipt.get("low_battery"),
            Some(&dict(vec![("back-gate", py::int(4))])),
            "only the camera that sent nothing is named"
        );
        crate::best_effort::remove_dir_all(&dir);
    }

    /// ring-mqtt tries for 62 s (three 20 s requests) before it gives a snapshot up; the press waited
    /// 30 s at most, so a picture Ring sent on the third try (42 s, found live) came after the press had said Ring
    /// sent none. The press may wait as long as ring-mqtt tries.
    #[test]
    fn the_press_may_wait_as_long_as_ring_mqtt_tries() {
        let secs = std::time::Duration::from_secs;
        assert_eq!(wait_bound(65.0), secs(65));
        assert!(wait_bound(MAX_WAIT_S) >= secs(RING_MQTT_SNAPSHOT_TRIES_S));
        assert_eq!(
            wait_bound(1e9),
            std::time::Duration::from_secs_f64(MAX_WAIT_S)
        );
        assert_eq!(wait_bound(-1.0), std::time::Duration::ZERO);
        // A NaN or infinite wait must not panic in from_secs_f64 (origin's non-finite rule, kept in the merge).
        assert_eq!(wait_bound(f64::NAN), secs(10));
        assert_eq!(wait_bound(f64::INFINITY), secs(10));
    }

    #[test]
    fn the_press_is_a_qos0_publish_of_press_on_the_command_topic() {
        let (port, seen) = crate::mqtt::tests::recording_broker();
        let mut client =
            crate::mqtt::Subscriber::connect("127.0.0.1", port, Some("u"), Some("p"), "home-test")
                .unwrap();
        client
            .send_message(
                "ring/loc-1/camera/aabbccddeeff/take_snapshot/command",
                b"PRESS",
            )
            .unwrap();
        drop(client);
        let frames = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            frames,
            vec![(
                "ring/loc-1/camera/aabbccddeeff/take_snapshot/command".to_string(),
                b"PRESS".to_vec()
            )]
        );
    }
}
