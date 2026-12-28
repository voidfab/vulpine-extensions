//! `homectl camera-ptz`, a nudge, a zoom step, a preset or the recenter of one PTZ camera.
//!
//! The camera's own row in the map's Frigate block names how it moves (`ptz.backend`), so the brain tool and the
//! Admin's thumbnail call one verb whatever the camera is:
//!
//! - `frigate_mqtt` (the default; any ONVIF camera Frigate drives): Frigate already holds the camera's ONVIF login, so
//!   vulpine holds none. The command publishes Frigate's own PTZ commands on `<prefix>/<camera>/ptz` (Frigate's MQTT
//!   contract, docs.frigate.video/integrations/mqtt): `MOVE_<UP|DOWN|LEFT|RIGHT>` starts a continuous
//!   move, `STOP` ends it, `preset_<name>` goes to a preset. A nudge is a bounded move: `MOVE_<dir>`, the camera's
//!   step of waiting, then `STOP` on the same connection. Row: `"ptz": true` or `{"presets": [...], "home": "<preset>",
//!   "step_ms": 200, "zoom": true, "zoom_step_ms": 300}`.
//!
//!   The step is the camera's own. `step_ms` on its row is how long one nudge moves
//!   ([`STEP_MIN_MS`] to [`STEP_MAX_MS`]; [`NUDGE_DEFAULT_S`] without it), so a camera with a fast motor gets a short
//!   step and a slow one a long step; `--seconds` on the command line still wins for one call. `"zoom": true` opts
//!   the camera in to `--zoom in|out` (`ZOOM_IN` / `ZOOM_OUT`, `zoom_step_ms` or the nudge's step of waiting, then
//!   `STOP`); without it a zoom is refused (`no_zoom`).
//! - `ha_buttons` (a camera Frigate cannot drive, such as a Eufy behind Home Assistant's eufy integration): the
//!   integration's own button entities through Home Assistant, with the map's token. A nudge is one `button.press`
//!   (the camera's fixed step; there is no STOP to send), a preset is `select.select_option` on the preset select,
//!   then `button.press` on its go-to-preset button. Row: `{"backend": "ha_buttons", "buttons": {"left": "button.…",
//!   "right": …, "up": …, "down": …}, "preset_select": "select.…", "go_to_preset": "button.…", "presets": [...],
//!   "home": "<preset>"}`. Each entity must be of its own domain. A zoom is one press of `buttons.zoom_in` or
//!   `buttons.zoom_out` when the row names them.
//!
//! Only a camera the map opts in can move. The recenter (`--home`) is the `home` preset; a listed `presets` closes the
//! names `--preset` takes. One line answers:
//!
//!   {"ok": true, "subject": "camera-3", "camera": "kitchen", "backend": "frigate_mqtt", "command": "MOVE_LEFT",
//!    "seconds": 0.5, "ms": 540}
//!   {"ok": false, "error": "not_ptz", "subject": "camera-1"}
//!
//! Exits: 0 moved, 2 refused (`unknown_subject`, `not_ptz`, `no_home_preset`, `unknown_preset`, `bad_preset`, `no_frigate`,
//! `no_command`, `no_zoom`, `bad_backend`), 3 the broker or Home Assistant refused or could not be reached.

use super::*;
use crate::cmds::Args;

/// A nudge's shortest and longest move, in seconds (Frigate moves at the camera's own speed while the move runs).
pub const NUDGE_MIN_S: f64 = 0.1;
pub const NUDGE_MAX_S: f64 = 2.0;
/// A nudge's move when neither the call nor the camera's row says (`step_ms`).
pub const NUDGE_DEFAULT_S: f64 = 0.5;
/// One Home Assistant call of an `ha_buttons` plan ends after this long. A preset or the recenter is two calls
/// (select, then go): 7 s at most, inside the 8 s the gateway gives the whole run (`camera_ptz::PTZ_TIMEOUT`). At
/// 10 s a call, the gateway's bound could end the run between the two, with the position selected and never gone to.
pub const HA_CALL_TIMEOUT_S: f64 = 3.5;
/// The bounds of a row's `step_ms` and `zoom_step_ms` (the same span as `--seconds`).
pub const STEP_MIN_MS: i64 = 100;
pub const STEP_MAX_MS: i64 = 2_000;

/// What one call asks of the camera.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// `--move <dir>`, for `seconds` when the call says (else the camera's own step).
    Move {
        direction: String,
        seconds: Option<f64>,
    },
    /// `--zoom in|out`, for `seconds` when the call says (else the camera's own zoom step).
    Zoom {
        direction: String,
        seconds: Option<f64>,
    },
    /// `--preset <name>`.
    Preset(String),
    /// `--home`: the map's `home` preset.
    Home,
}

/// One Home Assistant service call of an `ha_buttons` plan.
#[derive(Debug, Clone, PartialEq)]
pub struct HaCall {
    pub domain: &'static str,
    pub service: &'static str,
    pub entity_id: String,
    /// `select.select_option`'s option.
    pub option: Option<String>,
}

/// How a plan reaches the camera.
#[derive(Debug, Clone, PartialEq)]
pub enum Steps {
    /// Frigate's MQTT: the first payload, then (a nudge) the wait and the STOP, on `topic`.
    Mqtt {
        topic: String,
        first: String,
        then: Option<(f64, String)>,
    },
    /// Home Assistant's services, in order.
    Ha(Vec<HaCall>),
}

/// What one ask does: the camera, the receipt's command word and the steps.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub subject: String,
    pub camera: String,
    pub command: String,
    pub steps: Steps,
}

impl Plan {
    pub fn backend(&self) -> &'static str {
        match self.steps {
            Steps::Mqtt { .. } => "frigate_mqtt",
            Steps::Ha(_) => "ha_buttons",
        }
    }
}

/// A refusal: its closed word, and the presets the map lists when they help the answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub error: &'static str,
    pub presets: Vec<String>,
}

fn refuse(error: &'static str) -> Refusal {
    Refusal {
        error,
        presets: Vec::new(),
    }
}

fn refuse_with(error: &'static str, presets: &[String]) -> Refusal {
    Refusal {
        error,
        presets: presets.to_vec(),
    }
}

/// A nudge's seconds inside [`NUDGE_MIN_S`]..=[`NUDGE_MAX_S`]; a non-number is the default.
pub fn clamp_seconds(seconds: f64) -> f64 {
    if seconds.is_finite() {
        seconds.clamp(NUDGE_MIN_S, NUDGE_MAX_S)
    } else {
        NUDGE_DEFAULT_S
    }
}

/// A preset name Frigate's `preset_<name>` can carry: letters, digits, `_` and `-`, 1 to 40 of them.
pub fn preset_is_safe(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A preset select's option as the integration names it (`1 · HOME`, read from the eufy integration): 1 to
/// 40 bytes of printable text with no edge spaces. It is a JSON value of the select call, never a topic or a path.
pub fn ha_preset_is_safe(name: &str) -> bool {
    (1..=40).contains(&name.len()) && !name.chars().any(char::is_control) && name.trim() == name
}

/// `entity` is `<domain>.<object id>` with an object id of 1 to 80 of `[a-z0-9_]`.
pub fn entity_is(domain: &str, entity: &str) -> bool {
    entity
        .strip_prefix(domain)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|id| {
            (1..=80).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

fn strings_of(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Str(text) => Some(lossy(text)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn text_at(table: &Value, key: &str) -> Result<Option<String>, PyErr> {
    Ok(get(table, key)?.filter(|v| v.truthy()).map(text))
}

/// The preset `ask` names (`--home`: the row's `home`), checked by `safe` and against a listed `presets`.
fn preset_of(
    ask: &Ask,
    presets: &[String],
    home: Option<String>,
    safe: fn(&str) -> bool,
) -> Result<String, Refusal> {
    let name = match ask {
        Ask::Home => home
            .filter(|name| safe(name))
            .ok_or_else(|| refuse_with("no_home_preset", presets))?,
        Ask::Preset(name) => name.clone(),
        Ask::Move { .. } | Ask::Zoom { .. } => return Err(refuse("no_command")),
    };
    if !safe(&name) {
        return Err(refuse_with("bad_preset", presets));
    }
    if !presets.is_empty() && !presets.contains(&name) {
        return Err(refuse_with("unknown_preset", presets));
    }
    Ok(name)
}

/// A bounded move's command word (`MOVE_LEFT`, `ZOOM_IN`), whether it is a zoom, and the seconds the call asked.
fn direction_word(ask: &Ask) -> Option<(String, bool, Option<f64>)> {
    match ask {
        Ask::Move { direction, seconds } => {
            let word = direction.to_ascii_uppercase();
            matches!(word.as_str(), "UP" | "DOWN" | "LEFT" | "RIGHT")
                .then(|| (format!("MOVE_{word}"), false, *seconds))
        }
        Ask::Zoom { direction, seconds } => {
            let word = direction.to_ascii_uppercase();
            matches!(word.as_str(), "IN" | "OUT").then(|| (format!("ZOOM_{word}"), true, *seconds))
        }
        _ => None,
    }
}

/// A row's step under `key` in seconds, inside [`STEP_MIN_MS`]..=[`STEP_MAX_MS`]; `None` when the row has none
/// (or it is not a number).
fn step_at(ptz: &Value, key: &str) -> Result<Option<f64>, PyErr> {
    if !matches!(ptz, Value::Dict(_)) {
        return Ok(None);
    }
    Ok(match get(ptz, key)? {
        Some(v @ (Value::Int(_) | Value::Float(_))) => {
            let ms = py::as_f64(v);
            ms.is_finite()
                .then(|| ms.clamp(STEP_MIN_MS as f64, STEP_MAX_MS as f64) / 1_000.0)
        }
        _ => None,
    })
}

/// How long one bounded move runs: what the call asked, else the camera's own step (`zoom_step_ms` for a zoom, then
/// `step_ms`), else [`NUDGE_DEFAULT_S`].
pub fn step_seconds(ptz: &Value, zoom: bool, asked: Option<f64>) -> Result<f64, PyErr> {
    if let Some(seconds) = asked {
        return Ok(clamp_seconds(seconds));
    }
    let own = match zoom {
        true => step_at(ptz, "zoom_step_ms")?,
        false => None,
    };
    Ok(match own {
        Some(seconds) => seconds,
        None => step_at(ptz, "step_ms")?.unwrap_or(NUDGE_DEFAULT_S),
    })
}

/// Whether the row opts the camera in to zoom (`"zoom": true`).
fn zooms(ptz: &Value) -> Result<bool, PyErr> {
    Ok(matches!(ptz, Value::Dict(_))
        && get(ptz, "zoom")?.is_some_and(|v| matches!(v, Value::Bool(true))))
}

fn mqtt_steps(
    prefix: &str,
    camera: &str,
    ptz: &Value,
    ask: &Ask,
) -> Result<Result<(String, Steps), Refusal>, PyErr> {
    if !crate::guard::safe_mqtt_prefix(prefix) || !crate::guard::safe_mqtt_segment(camera) {
        return Ok(Err(refuse("bad_backend")));
    }
    let (presets, home) = match ptz {
        Value::Dict(_) => (strings_of(get(ptz, "presets")?), text_at(ptz, "home")?),
        _ => (Vec::new(), None),
    };
    let topic = format!("{prefix}/{camera}/ptz");
    if let Ask::Move { .. } | Ask::Zoom { .. } = ask {
        let Some((first, zoom, seconds)) = direction_word(ask) else {
            return Ok(Err(refuse("no_command")));
        };
        if zoom && !zooms(ptz)? {
            return Ok(Err(refuse("no_zoom")));
        }
        let hold = step_seconds(ptz, zoom, seconds)?;
        return Ok(Ok((
            first.clone(),
            Steps::Mqtt {
                topic,
                first,
                then: Some((hold, "STOP".to_string())),
            },
        )));
    }
    Ok(preset_of(ask, &presets, home, preset_is_safe).map(|name| {
        let first = format!("preset_{name}");
        (
            first.clone(),
            Steps::Mqtt {
                topic,
                first,
                then: None,
            },
        )
    }))
}

fn ha_steps(ptz: &Value, ask: &Ask) -> Result<Result<(String, Steps), Refusal>, PyErr> {
    let press = |entity: String| HaCall {
        domain: "button",
        service: "press",
        entity_id: entity,
        option: None,
    };
    if let Ask::Move { .. } | Ask::Zoom { .. } = ask {
        let Some((word, zoom, _)) = direction_word(ask) else {
            return Ok(Err(refuse("no_command")));
        };
        let buttons = or_dict(get(ptz, "buttons")?);
        // `MOVE_LEFT` presses `buttons.left`; `ZOOM_IN` presses `buttons.zoom_in`.
        let key = word.trim_start_matches("MOVE_").to_ascii_lowercase();
        let Some(entity) = text_at(&buttons, &key)? else {
            return Ok(Err(refuse(if zoom { "no_zoom" } else { "no_command" })));
        };
        if !entity_is("button", &entity) {
            return Ok(Err(refuse("bad_backend")));
        }
        return Ok(Ok((word, Steps::Ha(vec![press(entity)]))));
    }
    let presets = strings_of(get(ptz, "presets")?);
    let name = match preset_of(ask, &presets, text_at(ptz, "home")?, ha_preset_is_safe) {
        Ok(name) => name,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let (Some(select), Some(go)) = (
        text_at(ptz, "preset_select")?,
        text_at(ptz, "go_to_preset")?,
    ) else {
        return Ok(Err(refuse_with("no_home_preset", &presets)));
    };
    if !entity_is("select", &select) || !entity_is("button", &go) {
        return Ok(Err(refuse("bad_backend")));
    }
    Ok(Ok((
        format!("preset_{name}"),
        Steps::Ha(vec![
            HaCall {
                domain: "select",
                service: "select_option",
                entity_id: select,
                option: Some(name),
            },
            press(go),
        ]),
    )))
}

/// The plan for `ask` on `subject`, from the map's Frigate block: which camera, which backend, which steps.
pub fn plan(block: &Value, subject: &str, ask: &Ask) -> Result<Result<Plan, Refusal>, PyErr> {
    let prefix = text(&py::get_or(block, "topic_prefix", s("frigate"))?);
    let mut found: Option<(String, Value)> = None;
    for (camera, spec) in py::items(&or_dict(get(block, "cameras")?))? {
        let spec = or_dict(Some(&spec));
        if py::text_or_empty(get(&spec, "subject")?) == subject {
            found = Some((lossy(&camera), spec));
            break;
        }
    }
    let Some((camera, spec)) = found else {
        return Ok(Err(refuse("unknown_subject")));
    };
    let ptz = match get(&spec, "ptz")?.cloned() {
        Some(ptz @ (Value::Bool(true) | Value::Dict(_))) => ptz,
        _ => return Ok(Err(refuse("not_ptz"))),
    };
    let backend = match &ptz {
        Value::Dict(_) => text_at(&ptz, "backend")?.unwrap_or_else(|| "frigate_mqtt".into()),
        _ => "frigate_mqtt".into(),
    };
    let steps = match backend.as_str() {
        "frigate_mqtt" => mqtt_steps(&prefix, &camera, &ptz, ask)?,
        "ha_buttons" => ha_steps(&ptz, ask)?,
        _ => Err(refuse("bad_backend")),
    };
    Ok(steps.map(|(command, steps)| Plan {
        subject: subject.to_string(),
        camera,
        command,
        steps,
    }))
}

/// Publishes an MQTT plan on one connection: the first payload, the wait, then the STOP.
pub fn publish(
    client: &mut Subscriber,
    topic: &str,
    first: &str,
    then: &Option<(f64, String)>,
) -> Result<(), PyErr> {
    client.send_message(topic, first.as_bytes())?;
    if let Some((seconds, stop)) = then {
        std::thread::sleep(std::time::Duration::from_secs_f64(clamp_seconds(*seconds)));
        client.send_message(topic, stop.as_bytes())?;
    }
    Ok(())
}

/// Runs an `ha_buttons` plan's calls in order through Home Assistant's REST API.
pub fn call_ha(rest: &crate::ha::Rest, calls: &[HaCall]) -> Result<(), PyErr> {
    for call in calls {
        let mut data = dict(vec![("entity_id", s(&call.entity_id))]);
        if let Some(option) = &call.option {
            set(&mut data, "option", s(option));
        }
        rest.call(call.domain, call.service, &data)?;
    }
    Ok(())
}

fn refusal_receipt(subject: &str, refusal: &Refusal) -> Value {
    let mut out = dict(vec![
        ("ok", Value::Bool(false)),
        ("error", s(refusal.error)),
        ("subject", s(subject)),
    ]);
    if !refusal.presets.is_empty() {
        set(&mut out, "presets", py::list_s(&refusal.presets));
    }
    out
}

/// The ask the command line makes, or `None` when it names none (or more than one).
pub fn ask_of(args: &Args) -> Option<Ask> {
    let moving = args.str("move");
    let zoom = args.str("zoom");
    let preset = args.str("preset");
    let home = args.ns.flag("home");
    let seconds = args.ns.float("seconds");
    match (moving, zoom, preset, home) {
        (Some(direction), None, None, false) => Some(Ask::Move { direction, seconds }),
        (None, Some(direction), None, false) => Some(Ask::Zoom { direction, seconds }),
        (None, None, Some(name), false) => Some(Ask::Preset(name)),
        (None, None, None, true) => Some(Ask::Home),
        _ => None,
    }
}

/// `homectl camera-ptz` (its parser is `cmds::CAMERA_PTZ`).
pub fn cmd(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let started = std::time::Instant::now();
    let subject = args.str("subject").unwrap_or_default();
    let home = crate::home::load_map(ctx, &args.map)?;
    let Some(block) = home.get("frigate").filter(|b| b.truthy()).cloned() else {
        crate::cmds::print_receipt(ctx, &refusal_receipt(&subject, &refuse("no_frigate")))?;
        return Ok(2);
    };
    let Some(ask) = ask_of(args) else {
        crate::cmds::print_receipt(ctx, &refusal_receipt(&subject, &refuse("no_command")))?;
        return Ok(2);
    };
    let plan = match plan(&block, &subject, &ask)? {
        Ok(plan) => plan,
        Err(refusal) => {
            crate::cmds::print_receipt(ctx, &refusal_receipt(&subject, &refusal))?;
            return Ok(2);
        }
    };
    let sent = match &plan.steps {
        Steps::Mqtt { topic, first, then } => {
            let env = SourceEnv::from_ctx(ctx);
            connect(&block, &env, "vulpine-homectl-camera-ptz")
                .and_then(|mut c| publish(&mut c, topic, first, then))
        }
        Steps::Ha(calls) => crate::act::rest_for(ctx, &home)
            .and_then(|rest| call_ha(&rest.with_timeout(HA_CALL_TIMEOUT_S), calls)),
    };
    match sent {
        Ok(()) => {
            let mut receipt = dict(vec![
                ("ok", Value::Bool(true)),
                ("subject", s(&plan.subject)),
                ("camera", s(&plan.camera)),
                ("backend", s(plan.backend())),
                ("command", s(&plan.command)),
            ]);
            if let Steps::Mqtt {
                then: Some((seconds, _)),
                ..
            } = &plan.steps
            {
                set(&mut receipt, "seconds", Value::Float(*seconds));
            }
            set(
                &mut receipt,
                "ms",
                py::int(started.elapsed().as_millis() as i64),
            );
            crate::cmds::print_receipt(ctx, &receipt)?;
            Ok(0)
        }
        // `token_for` exits without a token: the ha_buttons camera cannot be reached either.
        Err(e) if e.name == "SystemExit" => {
            crate::cmds::print_receipt(
                ctx,
                &dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s("no_token")),
                    ("subject", s(&subject)),
                ]),
            )?;
            Ok(3)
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
                &dict(vec![
                    ("ok", Value::Bool(false)),
                    ("error", s(&error)),
                    ("subject", s(&subject)),
                ]),
            )?;
            Ok(3)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "camera_ptz_props.rs"]
mod props;

#[cfg(test)]
mod tests {
    use super::*;

    fn block() -> Value {
        py::loads(&pyjson::str_of(
            r#"{"cameras": {
                "kitchen": {"subject": "camera-3", "ptz": {"presets": ["sink", "door"], "home": "sink"}},
                "garage": {"subject": "camera-4", "ptz": {"step_ms": 200, "zoom": true, "zoom_step_ms": 350}},
                "shed": {"subject": "camera-8", "ptz": {"step_ms": 5, "zoom": true}},
                "hall": {"subject": "camera-2", "ptz": true},
                "drive": {"subject": "camera-1"},
                "den_cam": {"subject": "camera-6", "ptz": {"backend": "ha_buttons",
                    "buttons": {"left": "button.den_pan_left", "right": "button.den_pan_right",
                                "up": "button.den_tilt_up", "down": "button.den_tilt_down"},
                    "preset_select": "select.den_preset", "go_to_preset": "button.den_go_to_preset",
                    "presets": ["0", "1 · HOME"], "home": "1 · HOME"}},
                "odd": {"subject": "camera-7", "ptz": {"backend": "ha_buttons",
                    "buttons": {"left": "light.kitchen"}}}}}"#,
        ))
        .unwrap()
    }

    fn nudge(direction: &str, seconds: f64) -> Ask {
        Ask::Move {
            direction: direction.into(),
            seconds: Some(seconds),
        }
    }

    /// A press that names no seconds: the thumbnail's and the brain's.
    fn press(direction: &str) -> Ask {
        Ask::Move {
            direction: direction.into(),
            seconds: None,
        }
    }

    fn zoom(direction: &str) -> Ask {
        Ask::Zoom {
            direction: direction.into(),
            seconds: None,
        }
    }

    fn held(plan: &Plan) -> (String, f64) {
        match &plan.steps {
            Steps::Mqtt {
                first,
                then: Some((seconds, stop)),
                ..
            } => {
                assert_eq!(stop, "STOP");
                (first.clone(), *seconds)
            }
            other => panic!("a bounded move is a command, a wait and a STOP: {other:?}"),
        }
    }

    /// A press that names no seconds moves for the camera's own `step_ms`; a camera without one keeps the default; the
    /// call's own `--seconds` still wins; a step outside the bounds is brought inside them.
    #[test]
    fn a_nudge_moves_for_the_cameras_own_step() {
        assert_eq!(
            held(&planned("camera-4", &press("left"))),
            ("MOVE_LEFT".into(), 0.2)
        );
        assert_eq!(
            held(&planned("camera-3", &press("left"))),
            ("MOVE_LEFT".into(), NUDGE_DEFAULT_S)
        );
        assert_eq!(
            held(&planned("camera-2", &press("up"))),
            ("MOVE_UP".into(), NUDGE_DEFAULT_S),
            "`ptz: true` has no step of its own"
        );
        assert_eq!(held(&planned("camera-4", &nudge("left", 1.0))).1, 1.0);
        assert_eq!(held(&planned("camera-8", &press("right"))).1, 0.1);
    }

    /// A camera the map says zooms takes ZOOM_IN / ZOOM_OUT as a bounded move with its own step; any other
    /// camera refuses (`no_zoom`), and nothing is published for it.
    #[test]
    fn a_zoom_is_a_bounded_move_for_a_camera_the_map_says_zooms() {
        assert_eq!(
            held(&planned("camera-4", &zoom("in"))),
            ("ZOOM_IN".into(), 0.35)
        );
        assert_eq!(
            held(&planned("camera-4", &zoom("out"))),
            ("ZOOM_OUT".into(), 0.35)
        );
        // No zoom step of its own: the nudge's step (here brought up to the floor).
        assert_eq!(held(&planned("camera-8", &zoom("in"))).1, 0.1);
        assert_eq!(refused("camera-3", &zoom("in")).error, "no_zoom");
        assert_eq!(refused("camera-2", &zoom("out")).error, "no_zoom");
        assert_eq!(refused("camera-4", &zoom("sideways")).error, "no_command");
        // A Home Assistant camera zooms only when its row names the buttons.
        assert_eq!(refused("camera-6", &zoom("in")).error, "no_zoom");
        assert_eq!(refused("camera-1", &zoom("in")).error, "not_ptz");
    }

    fn planned(subject: &str, ask: &Ask) -> Plan {
        plan(&block(), subject, ask).unwrap().unwrap()
    }

    fn refused(subject: &str, ask: &Ask) -> Refusal {
        plan(&block(), subject, ask).unwrap().unwrap_err()
    }

    fn mqtt(first: &str, then: Option<(f64, &str)>) -> Steps {
        Steps::Mqtt {
            topic: "frigate/kitchen/ptz".into(),
            first: first.into(),
            then: then.map(|(s, w)| (s, w.to_string())),
        }
    }

    #[test]
    fn a_nudge_is_a_bounded_move_then_a_stop_on_the_cameras_ptz_topic() {
        let plan = planned("camera-3", &nudge("left", 0.5));
        assert_eq!(plan.camera, "kitchen");
        assert_eq!(plan.backend(), "frigate_mqtt");
        assert_eq!(plan.steps, mqtt("MOVE_LEFT", Some((0.5, "STOP"))));
        // Bounded both ways: a long ask is cut to the ceiling, a tiny one raised to the floor.
        let long = planned("camera-2", &nudge("UP", 30.0));
        assert!(matches!(long.steps, Steps::Mqtt { then: Some((s, _)), .. } if s == NUDGE_MAX_S));
        let tiny = planned("camera-2", &nudge("down", 0.0));
        assert!(matches!(tiny.steps, Steps::Mqtt { then: Some((s, _)), .. } if s == NUDGE_MIN_S));
        assert_eq!(
            refused("camera-2", &nudge("sideways", 0.5)).error,
            "no_command"
        );
    }

    #[test]
    fn only_a_camera_the_map_opts_in_moves() {
        assert_eq!(refused("camera-1", &nudge("left", 0.5)).error, "not_ptz");
        assert_eq!(
            refused("camera-9", &nudge("left", 0.5)).error,
            "unknown_subject"
        );
    }

    #[test]
    fn home_and_presets_are_frigates_preset_commands_and_the_map_closes_the_names() {
        assert_eq!(
            planned("camera-3", &Ask::Home).steps,
            mqtt("preset_sink", None)
        );
        assert_eq!(
            planned("camera-3", &Ask::Preset("door".into())).command,
            "preset_door"
        );
        let unknown = refused("camera-3", &Ask::Preset("roof".into()));
        assert_eq!(unknown.error, "unknown_preset");
        assert_eq!(
            unknown.presets,
            vec!["sink".to_string(), "door".to_string()]
        );
        // `ptz: true` lists no presets: any safe name goes to Frigate, and there is no recenter.
        assert_eq!(
            planned("camera-2", &Ask::Preset("porch".into())).command,
            "preset_porch"
        );
        assert_eq!(refused("camera-2", &Ask::Home).error, "no_home_preset");
        assert_eq!(
            refused("camera-2", &Ask::Preset("a/b".into())).error,
            "bad_preset"
        );
    }

    /// For a PTZ camera Frigate cannot drive, Home Assistant's integration exposes
    /// pan and tilt buttons and a preset select. A nudge is one press (the camera's own step, no STOP); a recenter
    /// selects the home preset and presses go-to-preset.
    #[test]
    fn an_ha_buttons_camera_nudges_by_one_press_and_recenters_by_select_then_press() {
        let left = planned("camera-6", &nudge("left", 0.5));
        assert_eq!(left.backend(), "ha_buttons");
        assert_eq!(left.command, "MOVE_LEFT");
        assert_eq!(
            left.steps,
            Steps::Ha(vec![HaCall {
                domain: "button",
                service: "press",
                entity_id: "button.den_pan_left".into(),
                option: None,
            }])
        );
        let home = planned("camera-6", &Ask::Home);
        assert_eq!(
            home.steps,
            Steps::Ha(vec![
                HaCall {
                    domain: "select",
                    service: "select_option",
                    entity_id: "select.den_preset".into(),
                    option: Some("1 · HOME".into()),
                },
                HaCall {
                    domain: "button",
                    service: "press",
                    entity_id: "button.den_go_to_preset".into(),
                    option: None,
                },
            ])
        );
        assert_eq!(
            refused("camera-6", &Ask::Preset("2 GATE".into())).error,
            "unknown_preset"
        );
        // An entity of the wrong domain is never called.
        assert_eq!(
            refused("camera-7", &nudge("left", 0.5)).error,
            "bad_backend"
        );
        assert_eq!(
            refused("camera-7", &nudge("right", 0.5)).error,
            "no_command"
        );
    }

    #[test]
    fn the_nudge_publishes_the_move_then_the_stop_on_one_connection() {
        let (port, seen) = crate::mqtt::tests::recording_broker();
        let mut client =
            crate::mqtt::Subscriber::connect("127.0.0.1", port, Some("u"), Some("p"), "home-test")
                .unwrap();
        let Steps::Mqtt { topic, first, then } = planned("camera-3", &nudge("right", 0.1)).steps
        else {
            panic!("a Frigate camera's nudge is MQTT");
        };
        let started = std::time::Instant::now();
        publish(&mut client, &topic, &first, &then).unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
        drop(client);
        let frames = seen
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            frames,
            vec![
                ("frigate/kitchen/ptz".to_string(), b"MOVE_RIGHT".to_vec()),
                ("frigate/kitchen/ptz".to_string(), b"STOP".to_vec()),
            ]
        );
    }

    /// A fake Home Assistant: answers `[]` to every request and hands back each request's first line and body.
    fn fake_ha(requests: usize) -> (u16, std::sync::mpsc::Receiver<(String, String)>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
                    .unwrap();
                tx.send((first.trim().to_string(), String::from_utf8(body).unwrap()))
                    .unwrap();
            }
        });
        (port, rx)
    }

    /// The longest an ha_buttons plan runs (two calls) ends inside the gateway's 8 s for the run, so the run
    /// is never ended between a position's select and its go; a call to a Home Assistant that is not there ends
    /// with an error, inside its own bound.
    #[test]
    fn an_ha_plans_two_calls_end_inside_the_gateways_bound_for_the_run() {
        const GATEWAY_RUN_S: f64 = 8.0;
        const _: () = assert!(2.0 * HA_CALL_TIMEOUT_S < GATEWAY_RUN_S - 0.5);
        let rest =
            crate::ha::Rest::new("http://127.0.0.1:1", "token").with_timeout(HA_CALL_TIMEOUT_S);
        let Steps::Ha(calls) = planned("camera-6", &Ask::Home).steps else {
            panic!("an ha_buttons camera's recenter is Home Assistant calls");
        };
        let started = std::time::Instant::now();
        assert!(call_ha(&rest, &calls).is_err(), "nothing listens there");
        assert!(started.elapsed() < std::time::Duration::from_secs_f64(HA_CALL_TIMEOUT_S));
    }

    #[test]
    fn an_ha_plan_calls_its_services_in_order() {
        let (port, seen) = fake_ha(2);
        let rest = crate::ha::Rest::new(&format!("http://127.0.0.1:{port}"), "token");
        let Steps::Ha(calls) = planned("camera-6", &Ask::Home).steps else {
            panic!("an ha_buttons camera's recenter is Home Assistant calls");
        };
        call_ha(&rest, &calls).unwrap();
        let wait = std::time::Duration::from_secs(5);
        let (line, body) = seen.recv_timeout(wait).unwrap();
        assert!(
            line.starts_with("POST /api/services/select/select_option "),
            "{line}"
        );
        assert_eq!(
            body,
            r#"{"entity_id": "select.den_preset", "option": "1 \u00b7 HOME"}"#
        );
        let (line, body) = seen.recv_timeout(wait).unwrap();
        assert!(
            line.starts_with("POST /api/services/button/press "),
            "{line}"
        );
        assert_eq!(body, r#"{"entity_id": "button.den_go_to_preset"}"#);
    }
}
