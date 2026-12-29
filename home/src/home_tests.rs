use super::*;

/// A context with a token and no upstream: whatever passes the gate ends as `upstream_unreachable`.
fn offline_ctx() -> crate::Ctx {
    crate::Ctx {
        env: vec![("HA_LONG_LIVED_TOKEN".into(), "made-up".into())],
        clock: crate::pytime::Clock::new(None).unwrap(),
        home_dir: ".".into(),
        map_file: "home.json".into(),
        token_file: "no-such-file.env".into(),
        ring_frames_dir: "ring-frames".into(),
    }
}

fn policy_for(kinds: &[&str]) -> crate::act::Policy {
    crate::act::Policy {
        allow_kinds: kinds.iter().map(|k| (*k).to_string()).collect(),
        confirm_subjects: Vec::new(),
        settle_s: 0.0,
        owner: None,
    }
}

#[test]
fn hazard_token_matches_appliance_and_critical_tokens_singular_plural_and_suffixed() {
    let cases = [
        ("Kitchen Fridge Plug", Some("fridge")),
        ("Kitchen Fridges", Some("fridge")),
        ("switch.fridge1", Some("fridge")),
        ("switch.fridges2", Some("fridge")),
        ("Basement Freezer", Some("freezer")),
        ("Basement Freezers", Some("freezer")),
        ("switch.freezer_2", Some("freezer")),
        ("Refrigerator Outlet", Some("refrigerator")),
        ("Refrigerators", Some("refrigerator")),
        ("switch.refrigerator1", Some("refrigerator")),
        ("Aquarium Pump", Some("aquarium")),
        ("Aquariums", Some("aquarium")),
        ("switch.aquarium_light_1", Some("aquarium")),
        ("Office Router", Some("router")),
        ("Routers", Some("router")),
        ("switch.router2", Some("router")),
        ("Server Rack", Some("server")),
        ("Servers", Some("server")),
        ("switch.server01", Some("server")),
        ("Medical CPAP", Some("medical")),
        ("Medicals", Some("medical")),
        ("switch.medical_outlet", Some("medical")),
        ("GA_rear_Door", Some("garage")),
        ("switch.gar_side_door", Some("garage")),
        ("Front Door", Some("door")),
        ("Patio Doors", Some("door")),
        ("den_Heating_Mat", Some("heat")),
        ("Heated Blanket", Some("heat")),
        ("Heat Lamp", Some("heat")),
        ("Space Heaters", Some("heater")),
        ("GA_Fan", None),
        ("Gar Plug", None),
        ("Doorbell Chime", None),
        ("Outdoor Plug", None),
        ("Theater Amp", None),
        ("Counter Plug", None),
        ("environment lamp", None),
        ("switch.coffee_maker", None),
    ];
    for (input, want) in cases {
        let v = s(input);
        assert_eq!(hazard_token(&[Some(&v)]).as_deref(), want, "input={input}");
    }
}

#[test]
fn subject_hazard_protects_switch_and_allows_non_hazard_switch() {
    let home = dict(vec![("subjects", dict(vec![]))]);
    let fridge = dict(vec![
        ("entity", s("switch.kitchen_fridge_plug")),
        ("kind", s("switch")),
        ("label", s("Fridge Plug")),
    ]);
    assert_eq!(
        subject_hazard(&home, "kitchen/fridge-plug", &fridge).unwrap(),
        Some("fridge".to_string())
    );
    let plain = dict(vec![
        ("entity", s("switch.kitchen_counter_plug")),
        ("kind", s("switch")),
        ("label", s("Counter Plug")),
    ]);
    assert_eq!(
        subject_hazard(&home, "kitchen/counter-plug", &plain).unwrap(),
        None
    );
    let fridge_light = dict(vec![
        ("entity", s("light.kitchen_fridge")),
        ("kind", s("light")),
        ("label", s("Fridge Light")),
    ]);
    assert_eq!(
        subject_hazard(&home, "kitchen/fridge-light", &fridge_light).unwrap(),
        None
    );
}

#[test]
fn init_proposes_confirm_and_act_refuses_ga_rear_door_and_den_heating_mat() {
    let states = vec![
        dict(vec![
            ("entity_id", s("switch.ga_rear_door")),
            ("state", s("off")),
            (
                "attributes",
                dict(vec![("friendly_name", s("GA_rear_Door"))]),
            ),
        ]),
        dict(vec![
            ("entity_id", s("switch.den_heating_mat")),
            ("state", s("off")),
            (
                "attributes",
                dict(vec![("friendly_name", s("den_Heating_Mat"))]),
            ),
        ]),
        dict(vec![
            ("entity_id", s("switch.ga_fan")),
            ("state", s("off")),
            ("attributes", dict(vec![("friendly_name", s("GA_Fan"))])),
        ]),
    ];
    let (subjects, proposal) = crate::run::propose_map(&states, &dict(vec![]), false).unwrap();
    assert_eq!(get(&proposal, "hazard_confirm").unwrap(), Some(&py::int(2)));

    let items = py::items(&subjects).unwrap();
    let find_entity = |entity: &str| -> (String, Value) {
        items
            .iter()
            .find(|(_, spec)| get(spec, "entity").unwrap().map(text).as_deref() == Some(entity))
            .map(|(k, v)| (lossy(k), v.clone()))
            .expect(entity)
    };

    for entity in ["switch.ga_rear_door", "switch.den_heating_mat"] {
        let (subj, spec) = find_entity(entity);
        assert_eq!(
            get(&spec, "tier").unwrap().map(text).as_deref(),
            Some("confirm"),
            "entity={entity}"
        );
        assert!(
            get(&spec, "hazard").unwrap().is_some_and(Value::truthy),
            "entity={entity}"
        );

        let home = dict(vec![("subjects", subjects.clone())]);
        let mut ctx = offline_ctx();
        let policy = policy_for(&["switch"]);
        let (receipt, code) = crate::act::act_one(
            &mut ctx,
            &home,
            &subj,
            "on",
            None,
            &policy,
            &crate::act::Upstream::PerCall,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(code, 2, "entity={entity}");
        assert_eq!(
            get(&receipt, "confirm_reason")
                .unwrap()
                .map(text)
                .as_deref(),
            Some("hazard_confirm_required"),
            "entity={entity}"
        );
    }

    let (_, fan_spec) = find_entity("switch.ga_fan");
    assert_eq!(get(&fan_spec, "tier").unwrap(), None);
    assert_eq!(get(&fan_spec, "hazard").unwrap(), None);
}

/// `init` proposes a thermostat: `climate` is an init domain.
#[test]
fn init_proposes_a_climate_subject_for_a_thermostat() {
    let states = vec![dict(vec![
        ("entity_id", s("climate.hallway_thermostat")),
        ("state", s("heat")),
        (
            "attributes",
            dict(vec![("friendly_name", s("Hallway Thermostat"))]),
        ),
    ])];
    assert_eq!(kind_for("climate.hallway_thermostat", None), "climate");
    let (subjects, proposal) = crate::run::propose_map(&states, &dict(vec![]), false).unwrap();
    assert_eq!(get(&proposal, "subjects").unwrap(), Some(&py::int(1)));
    let items = py::items(&subjects).unwrap();
    let (name, spec) = &items[0];
    assert_eq!(lossy(name), "hallway/thermostat");
    assert_eq!(
        get(spec, "kind").unwrap().map(text).as_deref(),
        Some("climate")
    );
    assert_eq!(get(spec, "tier").unwrap(), None);
}

fn row(entity: &str, kind: &str, extra: &[(&str, Value)]) -> Value {
    let mut spec = dict(vec![("entity", s(entity)), ("kind", s(kind))]);
    for (k, v) in extra {
        set(&mut spec, k, v.clone());
    }
    spec
}

/// The gate once read `tier: confirm` on switches only, and a scene or a plug on a light row
/// skipped the name check.
#[test]
fn the_hazard_gate_covers_scenes_plugs_on_light_rows_and_a_confirm_tier_on_every_kind() {
    let home = dict(vec![]);
    let off = dict(vec![("hazard_denylist", Value::Bool(false))]);
    let confirm = [("tier", s("confirm"))];
    let unlock = [("label", s("Unlock and go"))];
    let cases = [
        (
            "hall/scene-open",
            row("scene.open_garage", "scene", &[]),
            Some("garage"),
        ),
        (
            "hall/scene-out",
            row("scene.out", "scene", &unlock),
            Some("unlock"),
        ),
        (
            "garage/scene-bright",
            row("scene.bright", "scene", &[]),
            Some("garage"),
        ),
        ("hall/scene-movie", row("scene.movie", "scene", &[]), None),
        (
            "den/warm",
            row("switch.space_heater", "light", &[]),
            Some("heater"),
        ),
        ("den/corner", row("switch.corner_lamp", "light", &[]), None),
        (
            "garage/ceiling",
            row("light.garage_ceiling", "light", &[]),
            None,
        ),
        (
            "hall/scene-leaving",
            row("scene.leaving", "scene", &confirm),
            Some("map"),
        ),
        ("den/lamp", row("light.den", "light", &confirm), Some("map")),
        (
            "den/player",
            row("media_player.den", "media_player", &confirm),
            Some("map"),
        ),
        (
            "hall/warmth",
            row("climate.hall", "climate", &confirm),
            Some("map"),
        ),
        (
            "garage/player",
            row("media_player.garage", "media_player", &[]),
            None,
        ),
        ("hall/heat", row("climate.hall", "climate", &[]), None),
        // A lock's unlock asks with its own code, so the tier adds no second question.
        (
            "front-door/lock",
            row("lock.front_door", "lock", &confirm),
            None,
        ),
    ];
    for (subject, spec, want) in &cases {
        let got = subject_hazard(&home, subject, spec).unwrap();
        assert_eq!(got.as_deref(), *want, "{subject}");
        let got = subject_hazard(&off, subject, spec).unwrap();
        assert_eq!(got, None, "{subject}, denylist off");
        let mut lifted = spec.clone();
        set(&mut lifted, "allow_hazard", Value::Bool(true));
        let got = subject_hazard(&home, subject, &lifted).unwrap();
        assert_eq!(got, None, "{subject}, allowed");
    }
}

/// Every way to act on a subject (`act`, `undo`, `restore`) stops at the gate before it reaches Home Assistant.
#[test]
fn act_undo_and_restore_refuse_the_same_unconfirmed_hazards() {
    use crate::group::{act, restore, undo_plan, Extras};
    let confirm = [("tier", s("confirm"))];
    let subjects = dict(vec![
        ("hall/scene-open", row("scene.open_garage", "scene", &[])),
        (
            "hall/scene-leaving",
            row("scene.leaving", "scene", &confirm),
        ),
        ("den/warm", row("switch.space_heater", "light", &[])),
        (
            "den/player",
            row("media_player.den", "media_player", &confirm),
        ),
        ("hall/warmth", row("climate.hall", "climate", &confirm)),
        ("hall/scene-movie", row("scene.movie", "scene", &[])),
        ("front-door/lock", row("lock.front_door", "lock", &confirm)),
    ]);
    let home = dict(vec![
        ("upstream", dict(vec![("url", s("http://127.0.0.1:1"))])),
        ("subjects", subjects),
    ]);
    let policy = policy_for(&[
        "light",
        "switch",
        "scene",
        "media_player",
        "climate",
        "lock",
    ]);
    let mut ctx = offline_ctx();
    let answer = |(r, code): (Value, i32)| (code, r.get("reason").map(text).unwrap_or_default());
    let asks = (2, "confirmation_required".to_string());
    let passes = (3, "upstream_unreachable".to_string());
    let plain = Extras::default();
    let confirmed = Extras {
        confirmed: true,
        ..plain
    };
    for (subject, verb, value) in [
        ("hall/scene-open", "on", None),
        ("hall/scene-leaving", "on", None),
        ("den/warm", "on", None),
        ("den/warm", "off", None),
        ("den/warm", "toggle", None),
        ("den/player", "play", None),
        ("den/player", "volume", Some(py::int(20))),
        ("hall/warmth", "set_temperature", Some(py::int(20))),
    ] {
        let got = act(
            &mut ctx,
            &home,
            subject,
            verb,
            value.clone(),
            &policy,
            plain,
        )
        .unwrap();
        let why = got.0.get("confirm_reason").cloned();
        assert_eq!(answer(got), asks, "{subject} {verb}");
        assert_eq!(why, Some(s("hazard_confirm_required")), "{subject} {verb}");
        // One yes is enough: the confirmed act goes on to the upstream.
        let got = act(
            &mut ctx,
            &home,
            subject,
            verb,
            value.clone(),
            &policy,
            confirmed,
        )
        .unwrap();
        assert_eq!(answer(got), passes, "{subject} {verb}, confirmed");

        let mut step = dict(vec![("subject", s(subject)), ("verb", s(verb))]);
        if let Some(v) = value {
            set(&mut step, "value", v);
        }
        let got = undo_plan(&mut ctx, &home, "that", &[step], &policy).unwrap();
        assert_eq!(answer(got), asks, "undo {subject} {verb}");
    }
    let remembered = [dict(vec![("subject", s("den/warm")), ("verb", s("on"))])];
    for memory in [&remembered[..], &[]] {
        let got = restore(&mut ctx, &home, "den/warm", memory, &policy, None).unwrap();
        assert_eq!(answer(got), asks, "restore");
    }

    // An ordinary scene and a confirm-tier lock's `lock` ask nothing; its `unlock` asks once, for the code.
    for (subject, verb) in [("hall/scene-movie", "on"), ("front-door/lock", "lock")] {
        let got = act(&mut ctx, &home, subject, verb, None, &policy, plain).unwrap();
        assert_eq!(answer(got), passes, "{subject} {verb}");
    }
    let door = "front-door/lock";
    let got = act(&mut ctx, &home, door, "unlock", None, &policy, plain).unwrap();
    assert_eq!(got.0.get("requires"), Some(&s("confirm_code")));
    assert_eq!(answer(got), asks);
    let with_code = Extras {
        confirm_code: Some("made-up"),
        ..confirmed
    };
    let got = act(&mut ctx, &home, door, "unlock", None, &policy, with_code).unwrap();
    assert_eq!(answer(got), passes);
}
