use super::*;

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
        let mut ctx = crate::Ctx {
            env: Vec::new(),
            clock: crate::pytime::Clock::new(None).unwrap(),
            home_dir: ".".into(),
            map_file: "home.json".into(),
            token_file: "room-speaker.env".into(),
            ring_frames_dir: "ring-frames".into(),
        };
        let policy = crate::act::Policy {
            allow_kinds: vec!["switch".into()],
            confirm_subjects: Vec::new(),
            settle_s: 0.0,
            owner: None,
        };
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
