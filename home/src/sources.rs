//! The secondary sources of `homectl run`, each on its own thread with its own MQTT
//! connection: Frigate's events, reviews and stats as contract `event` / `status` lines, and Ring's event snapshots
//! kept as owner-only files (only `status` lines out). Never a `bye` (that is the
//! primary upstream's).
//!
//! The silent-bridge watch: each source also tells the gateway when it last heard a LIVE message as a
//! `traffic` line (at most one per [`TRAFFIC_EVERY_S`]; a retained message is the broker's memory and never counts),
//! and Ring listens on its whole `<prefix>/#` (the snapshot topics are inside it) so a bridge that went silent shows.

#[cfg(test)]
use std::os::unix::fs::PermissionsExt;

use crate::mqtt::Subscriber;
use crate::net::PyErr;
use crate::py::{self, dict, get, getv, or_dict, s, set, text};
use crate::pyjson::{self, lossy, Value};
use crate::run::emit;
use crate::Ctx;

/// What a source thread reads from the process: the environment, HOME and the config/state defaults.
#[derive(Clone)]
pub struct SourceEnv {
    env: Vec<(String, String)>,
    home: String,
    mqtt_env_default: String,
    ring_frames_default: String,
}

impl SourceEnv {
    pub fn from_ctx(ctx: &Ctx) -> SourceEnv {
        let names = ["MQTT_HOST", "MQTT_PORT", "MQTT_USER", "MQTT_PASSWORD"];
        SourceEnv {
            env: names
                .iter()
                .filter_map(|n| ctx.env(n).map(|v| (n.to_string(), v)))
                .collect(),
            home: ctx.home_dir.clone(),
            mqtt_env_default: vulpine_helper_support::roots::tilde(
                vulpine_helper_support::roots::Root::Config,
                "mqtt.env",
            ),
            ring_frames_default: ctx.ring_frames_dir.clone(),
        }
    }

    fn expand(&self, path: &str) -> String {
        match path.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", self.home.trim_end_matches('/'))
            }
            _ => path.to_string(),
        }
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round1(value: Option<&Value>) -> Value {
    match value {
        Some(v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => {
            let x = py::as_f64(v);
            if x.is_finite() {
                Value::Float(py::py_round_n(x, 1))
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

/// `frigate_health(message, cameras)`.
pub fn frigate_health(message: &Value, cameras: &Value) -> Result<Value, PyErr> {
    let detectors = or_dict(get(message, "detectors")?);
    let mut detector = Value::Null;
    let mut inference = Value::Null;
    for (name, spec) in py::items(&detectors)? {
        if matches!(spec, Value::Dict(_)) {
            detector = Value::Str(name);
            inference = round1(spec.get("inference_speed"));
            break;
        }
    }
    let service = or_dict(get(message, "service")?);
    let version = py::text_or_empty(get(&service, "version")?);
    let version = version.split('-').next().unwrap_or("").to_string();
    let all_stats = or_dict(get(message, "cameras")?);
    let mut rows = Vec::new();
    for (camera, spec) in py::items(cameras)? {
        let Some(stats) = all_stats
            .get(&lossy(&camera))
            .filter(|v| matches!(v, Value::Dict(_)))
        else {
            continue;
        };
        rows.push(dict(vec![
            (
                "subject",
                py::get_or(&spec, "subject", Value::Str(camera.clone()))?,
            ),
            ("fps", round1(stats.get("camera_fps"))),
            ("detection_fps", round1(stats.get("detection_fps"))),
            ("skipped_fps", round1(stats.get("skipped_fps"))),
        ]));
    }
    let uptime = match get(&service, "uptime")? {
        Some(v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => {
            let x = py::as_f64(v);
            if x.is_finite() {
                py::int(x.trunc() as i64)
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    };
    let latest = match get(&service, "latest_version")? {
        Some(v) if v.truthy() => v.clone(),
        _ => Value::Null,
    };
    Ok(dict(vec![
        ("detector", detector),
        ("inference_ms", inference),
        ("detection_fps", round1(get(message, "detection_fps")?)),
        ("uptime_s", uptime),
        (
            "version",
            if version.is_empty() {
                Value::Null
            } else {
                s(&version)
            },
        ),
        ("latest_version", latest),
        ("cameras", Value::List(rows)),
    ]))
}

/// `frigate_rows(topic, payload, cameras, prefix)`.
pub fn frigate_rows(
    topic: &str,
    payload: &[u8],
    cameras: &Value,
    prefix: &str,
) -> Result<Option<Value>, PyErr> {
    let known = [
        format!("{prefix}/events"),
        format!("{prefix}/reviews"),
        format!("{prefix}/stats"),
    ];
    if !known.iter().any(|k| k == topic) {
        return Ok(None);
    }
    let Ok(decoded) = pyjson::decode_utf8(payload) else {
        return Ok(None);
    };
    let Ok(message) = pyjson::loads(&decoded) else {
        return Ok(None);
    };
    if !matches!(message, Value::Dict(_)) {
        return Ok(None);
    }
    if topic.ends_with("/stats") {
        return Ok(Some(dict(vec![
            ("type", s("status")),
            ("source", s("frigate")),
            ("state", s("connected")),
            ("health", frigate_health(&message, cameras)?),
        ])));
    }
    let after = match message.get("after").filter(|v| v.truthy()) {
        Some(a) => a.clone(),
        None => or_dict(message.get("before")),
    };
    let camera = getv(&after, "camera")?;
    let key = if camera.truthy() {
        text(&camera)
    } else {
        String::new()
    };
    let Some(spec) = get(cameras, &key)?.cloned() else {
        return Ok(None);
    };
    let phase = match message.get("type").filter(|v| v.truthy()) {
        Some(v) => text(v),
        None => "update".to_string(),
    };
    let mut base = dict(vec![
        ("type", s("event")),
        ("kind", s("camera")),
        ("source", s("frigate")),
        ("camera", camera.clone()),
        ("phase", s(&phase)),
    ]);
    for k in ["room", "place"] {
        if let Some(v) = get(&spec, k)?.filter(|v| v.truthy()) {
            set(&mut base, k, v.clone());
        }
    }
    if py::is_false(get(&spec, "announce")?) {
        set(&mut base, "announce", Value::Bool(false));
    }
    let subject = text(py::index(&spec, "subject")?);
    let strings = |v: Value| -> Result<Value, PyErr> {
        if !v.truthy() {
            return Ok(Value::List(Vec::new()));
        }
        Ok(Value::List(
            py::iter(&v)?.iter().map(|x| s(&text(x))).collect(),
        ))
    };
    if topic.ends_with("/events") {
        let label = match get(&after, "label")?.filter(|v| v.truthy()) {
            Some(v) => text(v),
            None => "object".to_string(),
        };
        let zones = match get(&after, "current_zones")?.filter(|v| v.truthy()) {
            Some(z) => z.clone(),
            None => getv(&after, "entered_zones")?,
        };
        let mut row = base;
        set(&mut row, "subject", s(&format!("{subject}/events")));
        set(&mut row, "state", s(&label));
        set(&mut row, "label", s(&label));
        set(&mut row, "zones", strings(zones)?);
        set(&mut row, "event_id", getv(&after, "id")?);
        if let Some(sub) = get(&after, "sub_label")?.filter(|v| v.truthy()) {
            let shown = match sub {
                Value::List(items) if !items.is_empty() => items[0].clone(),
                other => other.clone(),
            };
            set(&mut row, "sub_label", shown);
        }
        let score = match get(&after, "top_score")?.filter(|v| v.truthy()) {
            Some(v) => Some(v.clone()),
            None => get(&after, "score")?.cloned(),
        };
        if let Some(v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) = &score {
            let x = py::as_f64(v);
            if x.is_finite() {
                set(&mut row, "score", Value::Float(py::py_round_n(x, 3)));
            }
        }
        set(
            &mut row,
            "has_snapshot",
            Value::Bool(getv(&after, "has_snapshot")?.truthy()),
        );
        return Ok(Some(row));
    }
    let severity = match get(&after, "severity")?.filter(|v| v.truthy()) {
        Some(v) => text(v),
        None => "detection".to_string(),
    };
    let data = or_dict(get(&after, "data")?);
    let mut row = base;
    set(&mut row, "subject", s(&format!("{subject}/review")));
    set(&mut row, "state", s(&severity));
    set(&mut row, "label", s(&severity));
    set(&mut row, "objects", strings(getv(&data, "objects")?)?);
    set(&mut row, "zones", strings(getv(&data, "zones")?)?);
    set(&mut row, "review_id", getv(&after, "id")?);
    let detections = strings(getv(&data, "detections")?)?;
    if detections.truthy() {
        set(&mut row, "detections", detections);
    }
    Ok(Some(row))
}

/// `frigate_env(block)`: the broker's address and credentials.
fn frigate_env(block: &Value, env: &SourceEnv) -> Result<Vec<(String, String)>, PyErr> {
    let file = match get(block, "env_file")? {
        Some(v) => text(v),
        None => env.mqtt_env_default.clone(),
    };
    let file = crate::home::pure_path(&env.expand(&file));
    let mut values: Vec<(String, String)> = Vec::new();
    let put = |values: &mut Vec<(String, String)>, k: String, v: String| match values
        .iter_mut()
        .find(|(kk, _)| *kk == k)
    {
        Some(slot) => slot.1 = v,
        None => values.push((k, v)),
    };
    if std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
        let content = lossy(&crate::home::read_text(&file)?);
        for line in crate::splitlines(&content) {
            let line = py::strip(line);
            if line.is_empty() || line.starts_with('#') || !line.contains('=') {
                continue;
            }
            let (k, v) = line.split_once('=').unwrap_or((&line, ""));
            put(
                &mut values,
                py::strip(k),
                py::strip(v).trim_matches('"').to_string(),
            );
        }
    }
    for (k, v) in &env.env {
        put(&mut values, k.clone(), v.clone());
    }
    if !values.iter().any(|(k, _)| k == "MQTT_HOST") {
        let host = py::get_or(block, "host", s("127.0.0.1"))?;
        values.push(("MQTT_HOST".into(), text(&host)));
    }
    if !values.iter().any(|(k, _)| k == "MQTT_PORT") {
        let port = py::get_or(block, "port", py::int(1883))?;
        values.push(("MQTT_PORT".into(), text(&port)));
    }
    Ok(values)
}

fn value_of(values: &[(String, String)], key: &str) -> Option<String> {
    values
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn connect(block: &Value, env: &SourceEnv, default_id: &str) -> Result<Subscriber, PyErr> {
    let values = frigate_env(block, env)?;
    let port_text = value_of(&values, "MQTT_PORT").unwrap_or_default();
    let port: u16 = pyjson::py_int(&pyjson::str_of(&port_text))
        .and_then(|d| d.parse().ok())
        .ok_or_else(|| PyErr::new("ValueError", pyjson::int_error(&pyjson::str_of(&port_text))))?;
    let client_id = text(&py::get_or(block, "client_id", s(default_id))?);
    Subscriber::connect(
        &value_of(&values, "MQTT_HOST").unwrap_or_default(),
        port,
        value_of(&values, "MQTT_USER").as_deref(),
        value_of(&values, "MQTT_PASSWORD").as_deref(),
        &client_id,
    )
}

fn crash_line(e: &PyErr) {
    eprintln!(
        "Exception in thread:\nTraceback (most recent call last):\n  (vulpine-home port: no Python frames)\n{}",
        e.last_line()
    );
}

fn status(source: &str, state: &str, extra: Vec<(&str, Value)>) -> Value {
    let mut row = dict(vec![
        ("type", s("status")),
        ("source", s(source)),
        ("state", s(state)),
    ]);
    for (k, v) in extra {
        set(&mut row, k, v);
    }
    row
}

/// A source tells at most one `traffic` line this often; the gateway's quiet clock counts in hours.
pub const TRAFFIC_EVERY_S: f64 = 60.0;

/// When one source last heard a live message, told to the gateway as
/// `{"type": "traffic", "source": ..., "at_ms": ...}` at most once per [`TRAFFIC_EVERY_S`]. A retained message (the
/// broker's memory of an old one, sent on SUBSCRIBE) is never traffic: a bridge silent for days still has its
/// retained status on the broker.
pub struct Traffic {
    source: String,
    told_at: Option<f64>,
}

impl Traffic {
    pub fn new(source: &str) -> Traffic {
        Traffic {
            source: source.to_string(),
            told_at: None,
        }
    }

    /// The `traffic` line to tell for one message at `now` (unix seconds), if any.
    pub fn observe(&mut self, retained: bool, now: f64) -> Option<Value> {
        if retained || !now.is_finite() || self.told_at.is_some_and(|at| now - at < TRAFFIC_EVERY_S)
        {
            return None;
        }
        self.told_at = Some(now);
        Some(dict(vec![
            ("type", s("traffic")),
            ("source", s(&self.source)),
            ("at_ms", py::int((now * 1000.0).trunc() as i64)),
        ]))
    }
}

/// One source's loop: connect, say so, feed each message to `handle`, report a drop, back off, again.
fn source_loop(
    source: &str,
    block: &Value,
    env: &SourceEnv,
    default_id: &str,
    topics: &[String],
    mut handle: impl FnMut(&str, &[u8], bool) -> Result<(), PyErr>,
) -> Result<(), PyErr> {
    let mut reconnects: i64 = 0;
    loop {
        let session = (|| -> Result<(), PyErr> {
            let mut client = connect(block, env, default_id)?;
            client.subscribe(topics)?;
            let mut extra = Vec::new();
            if source == "frigate" {
                extra.push(("topics", py::list_s(topics)));
            }
            extra.push(("reconnect", Value::Bool(reconnects > 0)));
            emit(&status(source, "connected", extra))?;
            reconnects = 0;
            let mut traffic = Traffic::new(source);
            loop {
                let (topic, payload, retained) = client.next_flagged()?;
                if let Some(line) = traffic.observe(retained, now()) {
                    emit(&line)?;
                }
                handle(&topic, &payload, retained)?;
            }
        })();
        let Err(e) = session else { continue };
        if e.is_permission() {
            emit(&status(source, "refused", vec![("error", s(&e.msg))]))?;
            return Ok(());
        }
        if e.is_oserror() || e.is_connection_error() || e.is_value_error() {
            reconnects += 1;
            emit(&status(
                source,
                "disconnected",
                vec![
                    ("error", s(&e.named())),
                    ("reconnects", py::int(reconnects)),
                ],
            ))?;
            let wait = 60f64.min(2f64.powi(reconnects.min(6) as i32));
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
            continue;
        }
        return Err(e);
    }
}

/// `frigate_thread(block, emit)`.
pub fn frigate_thread(block: &Value, env: &SourceEnv) {
    let run = || -> Result<(), PyErr> {
        let cameras = or_dict(get(block, "cameras")?);
        let prefix = text(&py::get_or(block, "topic_prefix", s("frigate"))?);
        let topics: Vec<String> = ["events", "reviews", "stats"]
            .iter()
            .map(|t| format!("{prefix}/{t}"))
            .collect();
        source_loop(
            "frigate",
            block,
            env,
            "vulpine-homectl",
            &topics,
            |topic, payload, _retained| {
                if let Some(row) = frigate_rows(topic, payload, &cameras, &prefix)? {
                    emit(&row)?;
                }
                Ok(())
            },
        )
    };
    if let Err(e) = run() {
        crash_line(&e);
    }
}

// ---------------------------------------------------------------- Ring event snapshots

fn is_ring_device(t: &str) -> bool {
    t.len() == 12
        && t.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn is_ring_subject(t: &str) -> bool {
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && t.chars().count() <= 63
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn ring_topics(block: &Value) -> Result<Vec<String>, PyErr> {
    let prefix = text(&py::get_or(block, "topic_prefix", s("ring"))?);
    let location = match get(block, "location")?.filter(|v| v.truthy()) {
        Some(v) => text(v),
        None => "+".to_string(),
    };
    let base = format!("{prefix}/{location}/camera/+/snapshot");
    Ok(vec![format!("{base}/image"), format!("{base}/attributes")])
}

/// What the Ring source subscribes to: its whole `<prefix>/#` (the snapshot topics are inside it, and
/// `RingFrames` reads only those), so the silent-bridge watch hears every live message; `"watch": false` in the map's
/// `ring` block keeps the two snapshot topics alone.
pub fn ring_subscription(block: &Value) -> Result<Vec<String>, PyErr> {
    if !py::get_or(block, "watch", Value::Bool(true))?.truthy() {
        return ring_topics(block);
    }
    let prefix = text(&py::get_or(block, "topic_prefix", s("ring"))?);
    Ok(vec![format!("{prefix}/#")])
}

/// The latest event snapshot per mapped Ring device, on disk.
pub struct RingFrames {
    prefix: String,
    location: Option<String>,
    pub dir: String,
    retention_s: f64,
    max_bytes: usize,
    types: Vec<String>,
    subjects: Vec<(String, String)>,
    pending: Vec<(String, Vec<u8>, f64)>,
    now: fn() -> f64,
}

impl RingFrames {
    pub fn new(block: &Value, env: &SourceEnv, now: fn() -> f64) -> Result<RingFrames, PyErr> {
        let dir = match get(block, "frames_dir")?.filter(|v| v.truthy()) {
            Some(v) => text(v),
            None => env.ring_frames_default.clone(),
        };
        let types = match get(block, "event_types")?.filter(|v| v.truthy()) {
            Some(v) => py::iter(v)?.iter().map(text).collect(),
            // `on-demand` is the refresh's own snapshot (`ring-snapshot`); interval ones stay out.
            None => vec![
                "motion".to_string(),
                "ding".to_string(),
                "on-demand".to_string(),
            ],
        };
        let mut subjects = Vec::new();
        for (device, spec) in py::items(&or_dict(get(block, "cameras")?))? {
            let device = lossy(&device);
            let spec = or_dict(Some(&spec));
            let subject = py::text_or_empty(get(&spec, "subject")?);
            if is_ring_device(&device) && is_ring_subject(&subject) {
                subjects.push((device, subject));
            }
        }
        let number = |key: &str, default: f64| -> Result<f64, PyErr> {
            Ok(match get(block, key)? {
                None => default,
                Some(Value::Str(t)) => crate::argparse::py_float(&lossy(t)).ok_or_else(|| {
                    PyErr::new(
                        "ValueError",
                        format!("could not convert string to float: {}", pyjson::repr_str(t)),
                    )
                })?,
                Some(v) => py::as_f64(v),
            })
        };
        Ok(RingFrames {
            prefix: text(&py::get_or(block, "topic_prefix", s("ring"))?),
            location: get(block, "location")?.filter(|v| v.truthy()).map(text),
            dir: crate::home::pure_path(&env.expand(&dir)),
            retention_s: number("retention_s", 7.0 * 86_400.0)?,
            max_bytes: crate::float_cast::to_usize(number(
                "max_frame_bytes",
                2.0 * 1024.0 * 1024.0,
            )?),
            types,
            subjects,
            pending: Vec::new(),
            now,
        })
    }

    fn parse(&self, topic: &str) -> Option<(String, String)> {
        let parts: Vec<&str> = topic.split('/').collect();
        if parts.len() != 6 || parts[0] != self.prefix || parts[2] != "camera" {
            return None;
        }
        if parts[4] != "snapshot" || !matches!(parts[5], "image" | "attributes") {
            return None;
        }
        if self.location.as_deref().is_some_and(|l| parts[1] != l) {
            return None;
        }
        if !self.subjects.iter().any(|(d, _)| d == parts[3]) {
            return None;
        }
        Some((parts[3].to_string(), parts[5].to_string()))
    }

    /// One MQTT message; the stored frame's record when an attributes message completed an event frame.
    pub fn handle(&mut self, topic: &str, payload: &[u8]) -> Result<Option<Value>, PyErr> {
        let Some((device, leaf)) = self.parse(topic) else {
            return Ok(None);
        };
        if leaf == "image" {
            self.pending.retain(|(d, _, _)| *d != device);
            if payload.len() <= self.max_bytes
                && payload.len() > 4
                && payload.starts_with(&[0xFF, 0xD8, 0xFF])
            {
                self.pending.push((device, payload.to_vec(), (self.now)()));
            }
            return Ok(None);
        }
        let Some(at) = self.pending.iter().position(|(d, _, _)| *d == device) else {
            return Ok(None);
        };
        let (_, jpeg, received) = self.pending.remove(at);
        if (self.now)() - received > 30.0 {
            return Ok(None);
        }
        let Ok(decoded) = pyjson::decode_utf8(payload) else {
            return Ok(None);
        };
        let Ok(attributes) = pyjson::loads(&decoded) else {
            return Ok(None);
        };
        if !matches!(attributes, Value::Dict(_)) {
            return Ok(None);
        }
        let event = attributes.get("type").cloned().unwrap_or(Value::Null);
        let Value::Str(event) = event else {
            return Ok(None);
        };
        let event = lossy(&event);
        if event != ring_snapshot::ON_DEMAND && !self.types.contains(&event) {
            return Ok(None);
        }
        let stamp = match attributes.get("timestamp") {
            Some(v @ (Value::Int(_) | Value::Float(_))) => py::as_f64(v),
            _ => return Ok(None),
        };
        if stamp > (self.now)() + 300.0 || stamp <= 0.0 {
            return Ok(None);
        }
        let subject = self
            .subjects
            .iter()
            .find(|(d, _)| *d == device)
            .map(|(_, sub)| sub.clone())
            .unwrap_or_default();
        ring_snapshot::store(self, &subject, &jpeg, &event, stamp.trunc() as i64)
    }

    fn write(&self, subject: &str, jpeg: &[u8], event: &str, stamp: i64) -> Result<Value, PyErr> {
        crate::guard::prepare_dir_0700(&self.dir)
            .map_err(|e| crate::net::file_err(&e, &self.dir))?;
        let meta = dict(vec![
            ("subject", s(subject)),
            ("event", s(event)),
            ("timestamp", py::int(stamp)),
            ("received_at", py::int((self.now)().trunc() as i64)),
            ("bytes", py::int(jpeg.len() as i64)),
        ]);
        self.atomic(&format!("{subject}.jpg"), jpeg)?;
        self.atomic(
            &format!("{subject}.json"),
            crate::dumps(&meta, None).as_bytes(),
        )?;
        Ok(dict(vec![
            ("subject", s(subject)),
            ("event", s(event)),
            ("timestamp", py::int(stamp)),
            ("bytes", py::int(jpeg.len() as i64)),
            ("file", s(&format!("{subject}.jpg"))),
        ]))
    }

    fn atomic(&self, name: &str, data: &[u8]) -> Result<(), PyErr> {
        crate::guard::write_atomic_0600(&self.dir, name, data)
            .map_err(|e| crate::net::file_err(&e, &format!("{}/{name}", self.dir)))
    }

    /// Remove frames of cameras the map no longer names and frames older than the retention.
    pub fn prune(&self) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut files: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // The battery record is no picture's, and outlives them (ring_snapshot::BATTERY_FILE).
            .filter(|name| name != ring_snapshot::BATTERY_FILE)
            .collect();
        files.sort();
        let ordered: Vec<String> = files
            .iter()
            .filter(|f| f.ends_with(".json"))
            .chain(files.iter().filter(|f| f.ends_with(".jpg")))
            .cloned()
            .collect();
        let keep: Vec<&String> = self.subjects.iter().map(|(_, sub)| sub).collect();
        let mut removed = 0;
        for name in ordered {
            let (stem, suffix) = match name.rfind('.') {
                Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
                _ => (name.as_str(), ""),
            };
            let mut stale = !keep.iter().any(|k| *k == stem);
            if !stale && suffix == ".json" {
                let path = format!("{}/{name}", self.dir);
                stale = match crate::home::read_text(&path).and_then(|t| py::loads(&t)) {
                    Ok(Value::Dict(d)) => {
                        let v = Value::Dict(d);
                        match v.get("timestamp") {
                            Some(t @ (Value::Int(_) | Value::Float(_) | Value::Bool(_))) => {
                                (self.now)() - py::as_f64(t) > self.retention_s
                            }
                            _ => true,
                        }
                    }
                    _ => true,
                };
                if stale && std::fs::remove_file(format!("{}/{stem}.jpg", self.dir)).is_ok() {
                    removed += 1;
                }
            }
            if stale && std::fs::remove_file(format!("{}/{name}", self.dir)).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

#[path = "camera_ptz.rs"]
pub mod camera_ptz;
#[path = "ring_announcements.rs"]
mod ring_announcements;
#[path = "ring_snapshot.rs"]
pub mod ring_snapshot;
use ring_announcements::RingAnnouncements;

/// `ring_thread(block, emit)`.
pub fn ring_thread(block: &Value, env: &SourceEnv) {
    let run = || -> Result<(), PyErr> {
        let mut store = RingFrames::new(block, env, now)?;
        let mut announcements = RingAnnouncements::new(block)?;
        let mut image_retained = std::collections::HashMap::new();
        store.prune();
        let topics = ring_subscription(block)?;
        source_loop(
            "ring",
            block,
            env,
            "vulpine-homectl-ring",
            &topics,
            |topic, payload, retained| {
                if ring_snapshot::note_battery(&store, topic, payload)? {
                    return Ok(());
                }
                if let Some((device, leaf)) = store.parse(topic) {
                    if leaf == "image" {
                        image_retained.insert(device.clone(), retained);
                    }
                    if let Some(record) = store.handle(topic, payload)? {
                        let replayed = retained || image_retained.remove(&device).unwrap_or(true);
                        if let Some(row) = announcements.event(&record, replayed, now())? {
                            emit(&row)?;
                        }
                        store.prune();
                    }
                }
                Ok(())
            },
        )
    };
    if let Err(e) = run() {
        crash_line(&e);
    }
}

#[cfg(test)]
#[path = "sources_tests.rs"]
mod tests;
