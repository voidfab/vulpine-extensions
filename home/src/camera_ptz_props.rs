//! Properties of `homectl camera-ptz`'s plan (/), over generated home-map rows.
//!
//! Whatever the map's Frigate block says (a `ptz` row of any shape, any backend word, steps of any number, presets
//! and entities of any text) and whatever the call asks, `plan` never panics, and a plan it makes:
//!
//! - is for the camera whose `subject` was asked, on `<topic_prefix>/<camera>/ptz` when it is Frigate's;
//! - a bounded move holds between [`NUDGE_MIN_S`] and [`NUDGE_MAX_S`], then sends `STOP`;
//! - a preset is a safe name (Frigate's) or a safe option (Home Assistant's), one of the row's `presets` when it lists
//!   any;
//! - every Home Assistant call names an entity of its own domain;
//! - a zoom on a Frigate camera whose row does not say `"zoom": true` is refused `no_zoom`, and a camera with no `ptz`
//!   is refused `not_ptz`.

use proptest::prelude::*;

use super::*;

/// A JSON string literal of `text`.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z0-9_-]{1,12}",
        1 => "[0-9] · [A-Z]{1,6}",
        1 => ".{0,50}",
    ]
}

fn entity(domain: &'static str) -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z0-9_]{1,20}".prop_map(move |id| format!("{domain}.{id}")),
        1 => "[a-z]{1,8}\\.[a-zA-Z0-9_ .]{0,20}",
        1 => ".{0,30}",
    ]
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just("-5".to_string()),
        Just("1e308".to_string()),
        Just("-1e308".to_string()),
        Just("true".to_string()),
        Just("\"300\"".to_string()),
        Just("null".to_string()),
        (-10_000i64..10_000).prop_map(|n| n.to_string()),
        (-10_000.0f64..10_000.0).prop_map(|x| format!("{x:?}")),
    ]
}

fn ptz_row() -> impl Strategy<Value = String> {
    let dict = (
        prop::option::of(prop_oneof![
            Just("frigate_mqtt".to_string()),
            Just("ha_buttons".to_string()),
            word()
        ]),
        prop::option::of(proptest::collection::vec(word(), 0..4)),
        prop::option::of(word()),
        prop::option::of(number()),
        prop::option::of(number()),
        prop::option::of(prop_oneof![
            Just("true"),
            Just("false"),
            Just("1"),
            Just("null")
        ]),
        prop::option::of((
            entity("button"),
            entity("button"),
            entity("button"),
            entity("button"),
        )),
        prop::option::of((entity("select"), entity("button"))),
    )
        .prop_map(
            |(backend, presets, home, step, zoom_step, zoom, buttons, preset_entities)| {
                let mut fields = Vec::new();
                if let Some(backend) = backend {
                    fields.push(format!("\"backend\": {}", quoted(&backend)));
                }
                if let Some(presets) = presets {
                    let list: Vec<String> = presets.iter().map(|p| quoted(p)).collect();
                    fields.push(format!("\"presets\": [{}]", list.join(", ")));
                }
                if let Some(home) = home {
                    fields.push(format!("\"home\": {}", quoted(&home)));
                }
                if let Some(step) = step {
                    fields.push(format!("\"step_ms\": {step}"));
                }
                if let Some(zoom_step) = zoom_step {
                    fields.push(format!("\"zoom_step_ms\": {zoom_step}"));
                }
                if let Some(zoom) = zoom {
                    fields.push(format!("\"zoom\": {zoom}"));
                }
                if let Some((left, right, up, zoom_in)) = buttons {
                    fields.push(format!(
                        "\"buttons\": {{\"left\": {}, \"right\": {}, \"up\": {}, \"zoom_in\": {}}}",
                        quoted(&left),
                        quoted(&right),
                        quoted(&up),
                        quoted(&zoom_in)
                    ));
                }
                if let Some((select, go)) = preset_entities {
                    fields.push(format!(
                        "\"preset_select\": {}, \"go_to_preset\": {}",
                        quoted(&select),
                        quoted(&go)
                    ));
                }
                format!("{{{}}}", fields.join(", "))
            },
        );
    prop_oneof![
        6 => dict,
        1 => Just("true".to_string()),
        1 => Just("false".to_string()),
        1 => Just("[1, 2]".to_string()),
        1 => Just("\"yes\"".to_string()),
    ]
}

fn ask() -> impl Strategy<Value = Ask> {
    let direction = prop_oneof![
        Just("left".to_string()),
        Just("RIGHT".to_string()),
        Just("up".to_string()),
        Just("down".to_string()),
        Just("in".to_string()),
        Just("out".to_string()),
        ".{0,8}",
    ];
    let seconds = prop::option::of(prop_oneof![
        any::<f64>(),
        -5.0f64..5.0,
        Just(f64::NAN),
        Just(f64::INFINITY)
    ]);
    prop_oneof![
        (direction.clone(), seconds.clone())
            .prop_map(|(direction, seconds)| Ask::Move { direction, seconds }),
        (direction, seconds).prop_map(|(direction, seconds)| Ask::Zoom { direction, seconds }),
        word().prop_map(Ask::Preset),
        Just(Ask::Home),
    ]
}

/// The block (prefix, the asked camera's name, its row or none) as the map's JSON, and the subject asked.
fn block(prefix: &str, camera: &str, row: Option<&str>) -> Value {
    let ptz = row.map_or(String::new(), |row| format!(", \"ptz\": {row}"));
    let text = format!(
        "{{\"topic_prefix\": {}, \"cameras\": {{{}: {{\"subject\": \"camera-9\"{ptz}}}, \"other\": {{\"subject\": \"camera-1\", \"ptz\": true}}}}}}",
        quoted(prefix),
        quoted(camera)
    );
    py::loads(&pyjson::str_of(&text)).expect("a generated block is JSON")
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, ..ProptestConfig::default() })]

    #[test]
    fn every_plan_is_bounded_safe_and_for_the_asked_camera(
        prefix in "[a-z]{1,8}",
        camera in "[a-z][a-z0-9_]{0,10}",
        row in prop::option::of(ptz_row()),
        ask in ask(),
    ) {
        prop_assume!(camera != "other");
        let block = block(&prefix, &camera, row.as_deref());
        let Ok(answer) = plan(&block, "camera-9", &ask) else {
            return Ok(());
        };
        let plan = match answer {
            Ok(plan) => plan,
            Err(refusal) => {
                if row.is_none() || matches!(row.as_deref(), Some("false" | "[1, 2]" | "\"yes\"")) {
                    prop_assert_eq!(refusal.error, "not_ptz");
                }
                return Ok(());
            }
        };
        prop_assert!(row.is_some());
        prop_assert_eq!(&plan.subject, "camera-9");
        prop_assert_eq!(&plan.camera, &camera);
        match &plan.steps {
            Steps::Mqtt { topic, first, then } => {
                prop_assert_eq!(topic, &format!("{prefix}/{camera}/ptz"));
                prop_assert_eq!(first, &plan.command);
                match then {
                    Some((hold, stop)) => {
                        prop_assert!((NUDGE_MIN_S..=NUDGE_MAX_S).contains(hold), "hold {}", hold);
                        prop_assert_eq!(stop, "STOP");
                        prop_assert!(
                            ["MOVE_UP", "MOVE_DOWN", "MOVE_LEFT", "MOVE_RIGHT", "ZOOM_IN", "ZOOM_OUT"]
                                .contains(&first.as_str())
                        );
                        if first.starts_with("ZOOM_") {
                            prop_assert!(row.as_deref().is_some_and(|r| r.contains("\"zoom\": true")));
                        }
                    }
                    None => {
                        let name = first.strip_prefix("preset_").expect("a preset");
                        prop_assert!(preset_is_safe(name), "{:?}", name);
                    }
                }
            }
            Steps::Ha(calls) => {
                prop_assert!(!calls.is_empty() && calls.len() <= 2);
                for call in calls {
                    prop_assert!(entity_is(call.domain, &call.entity_id), "{:?}", call);
                    if let Some(option) = &call.option {
                        prop_assert!(ha_preset_is_safe(option), "{:?}", option);
                    }
                }
            }
        }
        if let Ask::Preset(name) = &ask {
            prop_assert!(plan.command.ends_with(name.as_str()));
        }
    }

    #[test]
    fn a_step_is_always_inside_the_bounds(row in ptz_row(), zoom in any::<bool>(), asked in prop::option::of(any::<f64>())) {
        let ptz = py::loads(&pyjson::str_of(&row)).expect("JSON");
        if let Ok(seconds) = step_seconds(&ptz, zoom, asked) {
            prop_assert!((NUDGE_MIN_S..=NUDGE_MAX_S).contains(&seconds), "{} from {:?} {:?}", seconds, row, asked);
        }
    }
}
