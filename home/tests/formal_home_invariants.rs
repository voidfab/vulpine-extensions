use std::collections::BTreeSet;

use proptest::prelude::*;
use vulpine_home::act;
use vulpine_home::argparse::{Kind, Opt, Parser};
use vulpine_home::home::{self, FILLER_WORDS};
use vulpine_home::isodate;
use vulpine_home::py::{self, dict, int, list_s, s};
use vulpine_home::pyjson::{str_of, Value};
use vulpine_home::resolve;

fn pyjson_value_strat() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-1_000_000i64..=1_000_000i64).prop_map(int),
        (-10_000.0f64..=10_000.0f64)
            .prop_filter("finite", |x| x.is_finite())
            .prop_map(|x| Value::Float(if x == 0.0 { 0.0 } else { x })),
        "\\PC{0,40}".prop_map(|t| s(&t)),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::List),
            prop::collection::btree_map("[a-z_]{1,8}", inner, 0..4).prop_map(|m| {
                Value::Dict(m.into_iter().map(|(k, v)| (str_of(&k), v)).collect())
            }),
        ]
    })
}

fn room_word_strat() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("office".to_string()),
        Just("kitchen".to_string()),
        Just("bedroom".to_string()),
        Just("hallway".to_string()),
        Just("garage".to_string()),
        Just("patio".to_string()),
        Just("studio".to_string()),
    ]
}

fn thing_word_strat() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("desk".to_string()),
        Just("ceiling".to_string()),
        Just("corner".to_string()),
        Just("counter".to_string()),
        Just("strip".to_string()),
        Just("wall".to_string()),
        Just("front".to_string()),
        Just("accent".to_string()),
    ]
}

fn safe_kind_strat() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("light"),
        Just("switch"),
        Just("scene"),
        Just("lock"),
        Just("camera"),
        Just("other"),
    ]
}

fn hazard_word_strat() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("heater"),
        Just("heat"),
        Just("garage"),
        Just("door"),
        Just("gate"),
        Just("sprinkler"),
        Just("valve"),
        Just("water"),
        Just("pump"),
        Just("oven"),
        Just("stove"),
        Just("kettle"),
        Just("furnace"),
        Just("boiler"),
        Just("hvac"),
        Just("thermostat"),
        Just("lock"),
        Just("deadbolt"),
        Just("alarm"),
        Just("fridge"),
        Just("freezer"),
        Just("refrigerator"),
        Just("aquarium"),
        Just("router"),
        Just("server"),
        Just("medical"),
    ]
}

fn build_home(entries: Vec<(String, Value)>, fuzzy_tier: bool) -> Value {
    let subjects = Value::Dict(entries.into_iter().map(|(k, v)| (str_of(&k), v)).collect());
    dict(vec![
        ("subjects", subjects),
        ("fuzzy_tier", Value::Bool(fuzzy_tier)),
    ])
}

fn make_spec(kind: &str, entity: &str, label: &str, aliases: &[&str]) -> Value {
    let mut fields = vec![
        ("kind", s(kind)),
        ("entity", s(entity)),
        ("label", s(label)),
    ];
    if !aliases.is_empty() {
        fields.push(("aliases", list_s(aliases)));
    }
    dict(fields)
}

const TEST_SUB: Parser = Parser {
    prog: "h act",
    usage: "usage: h act [-h] --subject S [--value V] [--pair A B] [--mode M] [--dry | --no-dry]\n",
    help: "ACT\n",
    opts: &[
        Opt {
            names: &["--subject"],
            kind: Kind::Store,
            dest: "subject",
            required: true,
        },
        Opt {
            names: &["--value"],
            kind: Kind::StoreFloat,
            dest: "value",
            required: false,
        },
        Opt {
            names: &["--count"],
            kind: Kind::StoreInt,
            dest: "count",
            required: false,
        },
        Opt {
            names: &["--pair"],
            kind: Kind::Store2,
            dest: "pair",
            required: false,
        },
        Opt {
            names: &["--mode"],
            kind: Kind::Choice(&["fast", "safe"]),
            dest: "mode",
            required: false,
        },
        Opt {
            names: &["--dry", "--no-dry"],
            kind: Kind::BoolOptional,
            dest: "dry",
            required: false,
        },
    ],
    commands: &[],
};

const TEST_TOP: Parser = Parser {
    prog: "h",
    usage: "usage: h [-h] [--verbose] {act} ...\n",
    help: "TOP\n",
    opts: &[Opt {
        names: &["--verbose", "-v"],
        kind: Kind::StoreTrue,
        dest: "verbose",
        required: false,
    }],
    commands: &[("act", &TEST_SUB)],
};

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_canonicalizers_are_total_and_idempotent(raw in "\\PC{0,160}") {
        let sl = py::slug(&raw);
        prop_assert_eq!(py::slug(&sl), sl.clone(), "slug must be idempotent");
        prop_assert!(py::is_kebab(&sl), "slug must always be valid kebab: {sl:?}");
        prop_assert!(!sl.starts_with('-') && !sl.ends_with('-') && !sl.contains("--"));

        let ak = home::alias_key(&raw);
        prop_assert_eq!(home::alias_key(&ak), ak.clone(), "alias_key must be idempotent");
        prop_assert!(!ak.starts_with(' ') && !ak.ends_with(' ') && !ak.contains("  "));
        for word in ak.split(' ').filter(|w| !w.is_empty()) {
            prop_assert!(!FILLER_WORDS.contains(&word), "filler leaked into alias_key: {word}");
        }

        let pp = home::pure_path(&raw);
        prop_assert_eq!(home::pure_path(&pp), pp.clone(), "pure_path must be idempotent");
        prop_assert!(!pp.is_empty());
        prop_assert!(!pp.contains("/./"));
        if pp != "/" && pp != "//" {
            prop_assert!(!pp.ends_with('/'));
        }

        let cf = py::casefold(&raw);
        prop_assert_eq!(py::casefold(&cf), cf, "casefold must be idempotent");

        let st = py::strip(&raw);
        prop_assert_eq!(py::strip(&st), st, "strip must be idempotent");
    }

    #[test]
    fn prop_pyjson_totality_and_roundtrip(
        raw_bytes in prop::collection::vec(any::<u8>(), 0..128),
        raw_str in "\\PC{0,128}",
        depth in 1usize..600usize,
        val in pyjson_value_strat(),
    ) {
        drop(py::loads_bytes(&raw_bytes));
        drop(py::loads(&str_of(&raw_str)));
        let nested = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        drop(py::loads(&str_of(&nested)));

        let dumped = vulpine_home::dumps(&val, None);
        let decoded = py::loads(&str_of(&dumped)).expect("dumped JSON must decode");
        prop_assert!(py::py_eq(&val, &decoded), "pretty roundtrip mismatch");

        let compact = vulpine_home::dumps_compact(&val);
        let decoded_compact = py::loads(&str_of(&compact)).expect("compact JSON must decode");
        prop_assert!(py::py_eq(&val, &decoded_compact), "compact roundtrip mismatch");
    }

    #[test]
    fn prop_isodate_and_argparse_totality(
        raw in "\\PC{0,64}",
        sep in prop_oneof![Just("T"), Just(" "), Just("é"), Just("😀")],
        year in 1i64..=9999i64,
        month in 1i64..=12i64,
        day in 1i64..=28i64,
        hour in 0i64..=23i64,
        minute in 0i64..=59i64,
        second in 0i64..=59i64,
        argv in prop::collection::vec(
            prop_oneof![
                Just("act".to_string()),
                Just("--subject".to_string()),
                Just("--value".to_string()),
                Just("--count".to_string()),
                Just("--pair".to_string()),
                Just("--mode".to_string()),
                Just("--dry".to_string()),
                Just("--no-dry".to_string()),
                Just("-h".to_string()),
                Just("-h=".to_string()),
                Just("--".to_string()),
                "\\PC{0,24}",
            ],
            0..10
        ),
    ) {
        let _ = isodate::fromisoformat(&str_of(&raw));
        let _ = isodate::iso_ms(Some(&s(&raw)));
        let valid = format!("{year:04}-{month:02}-{day:02}{sep}{hour:02}:{minute:02}:{second:02}Z");
        let parsed_a = isodate::iso_ms(Some(&s(&valid)));
        let parsed_b = isodate::iso_ms(Some(&s(&valid)));
        prop_assert!(parsed_a.is_some(), "valid iso timestamp failed: {valid}");
        prop_assert_eq!(parsed_a, parsed_b);

        drop(TEST_TOP.parse(&argv));
        let _ = vulpine_home::argparse::py_float(&raw);
    }

    #[test]
    fn prop_subject_key_and_zone_validation(
        room in "[a-z0-9-]{1,12}",
        thing in "[a-z0-9-]{1,12}",
        bad_char in prop_oneof![Just("."), Just(".."), Just("A"), Just(" "), Just("/"), Just("_"), Just("\0")],
        zone_name in "[a-z0-9-]{1,12}",
        bad_zone in "[A-Z._ ]{1,8}",
    ) {
        let valid_key = format!("{room}/{thing}");
        prop_assert!(py::is_subject_key(&valid_key));
        let bad_key = format!("{room}{bad_char}/{thing}");
        prop_assert!(!py::is_subject_key(&bad_key));
        prop_assert!(!py::is_subject_key(&room));

        let valid_zones = dict(vec![(
            zone_name.as_str(),
            dict(vec![
                ("rooms", list_s(&[room.as_str()])),
                ("aliases", list_s(&["upstairs"])),
            ]),
        )]);
        prop_assert_eq!(home::check_zones(Some(&valid_zones)).unwrap(), None);

        let invalid_zone_name = dict(vec![(bad_zone.as_str(), list_s(&[room.as_str()]))]);
        prop_assert!(home::check_zones(Some(&invalid_zone_name)).unwrap().is_some());

        let invalid_room = dict(vec![(zone_name.as_str(), list_s(&[bad_zone.as_str()]))]);
        prop_assert!(home::check_zones(Some(&invalid_room)).unwrap().is_some());
    }

    #[test]
    fn prop_hazard_denylist_protects_every_hazardous_switch_scene_and_plug(
        hazard in hazard_word_strat(),
        prefix in "[a-z]{0,6}",
        suffix_digits in prop::option::of(0u8..=99u8),
        plural in any::<bool>(),
        uppercase in any::<bool>(),
        delim in prop_oneof![Just("_"), Just("-"), Just(" ")],
        field_slot in 0u8..3u8,
        kind in safe_kind_strat(),
        allow_hazard in any::<bool>(),
        denylist_on in any::<bool>(),
    ) {
        let mut word = hazard.to_string();
        if plural {
            word.push('s');
        }
        if let Some(d) = suffix_digits {
            word.push_str(&d.to_string());
        }
        if uppercase {
            word = word.to_uppercase();
        }
        let phrase = if prefix.is_empty() {
            word
        } else {
            format!("{prefix}{delim}{word}")
        };

        let (entity, label, subject) = match field_slot {
            0 => (format!("switch.{phrase}"), "Plain Plug".to_string(), "room/plain-plug".to_string()),
            1 => ("switch.plain_plug".to_string(), phrase, "room/plain-plug".to_string()),
            _ => ("switch.plain_plug".to_string(), "Plain Plug".to_string(), format!("room/{}", py::slug(&phrase))),
        };
        let home = dict(vec![("hazard_denylist", Value::Bool(denylist_on))]);
        let spec = dict(vec![
            ("kind", s(kind)),
            ("entity", s(&entity)),
            ("label", s(&label)),
            ("allow_hazard", Value::Bool(allow_hazard)),
        ]);

        let result = home::subject_hazard(&home, &subject, &spec).unwrap();
        // The entity is a `switch.*` in every case, so a light row here is a plug.
        let checked = matches!(kind, "switch" | "scene" | "light");
        if denylist_on && !allow_hazard && checked {
            prop_assert!(
                result.is_some(),
                "hazard missed for {kind}: entity={entity:?} label={label:?} subject={subject:?}"
            );
        } else {
            prop_assert!(result.is_none());
        }
    }

    #[test]
    fn prop_state_reduction_idempotent_and_brightness_clamped(
        kind in prop_oneof![Just("light"), Just("switch"), Just("scene"), Just("occupancy"), Just("person"), Just("lock"), Just("other")],
        old_state in prop_oneof![Just("on"), Just("off"), Just("home"), Just("away"), Just("locked"), Just("unlocked")],
        new_state in prop_oneof![Just("on"), Just("off"), Just("home"), Just("away"), Just("locked"), Just("unlocked")],
        brightness in -500i64..=1000i64,
        raw_media in "\\PC{0,24}",
    ) {
        let spec = dict(vec![
            ("kind", s(kind)),
            ("entity", s("light.study_lamp")),
            ("room", s("study")),
        ]);
        let state_obj = |st: &str| {
            dict(vec![
                ("state", s(st)),
                ("attributes", dict(vec![("brightness", int(brightness))])),
            ])
        };

        // Identical old and new states never emit a spurious event.
        let same = state_obj(old_state);
        prop_assert_eq!(
            home::reduce("study/lamp", &spec, Some(&same), &same).unwrap(),
            None
        );

        let old_v = state_obj(old_state);
        let new_v = state_obj(new_state);
        let reduced = home::reduce("study/lamp", &spec, Some(&old_v), &new_v).unwrap();
        if kind == "scene" {
            prop_assert_eq!(reduced, None);
        } else if let Some(row) = reduced {
            prop_assert_eq!(row.get("type"), Some(&s("event")));
            if kind == "light" {
                if let Some(Value::Int(b)) = row.get("brightness") {
                    let parsed: i64 = b.parse().expect("brightness int");
                    prop_assert!((0..=255).contains(&parsed), "brightness out of 0..=255: {parsed}");
                }
            }
        }

        let summary = act::summarize_state(kind, Some(&new_v)).unwrap();
        prop_assert!(summary.get("state").is_some());

        let ms = home::media_state(Some(&raw_media));
        prop_assert!(
            ["off", "idle", "playing", "paused", "unavailable", "unknown"].contains(&ms),
            "unexpected media_state vocabulary: {ms}"
        );
    }

    #[test]
    fn prop_damerau_levenshtein_and_fuzzy_ratio_metric_properties(
        a in "\\PC{0,20}",
        b in "\\PC{0,20}",
    ) {
        let ac: Vec<char> = a.chars().collect();
        let bc: Vec<char> = b.chars().collect();
        prop_assert_eq!(resolve::damerau_levenshtein(&ac, &ac), 0);
        prop_assert_eq!(
            resolve::damerau_levenshtein(&ac, &bc),
            resolve::damerau_levenshtein(&bc, &ac)
        );
        prop_assert!(resolve::damerau_levenshtein(&ac, &bc) <= ac.len().max(bc.len()));

        let r_ab = resolve::fuzzy_ratio(&a, &b);
        let r_ba = resolve::fuzzy_ratio(&b, &a);
        let r_aa = resolve::fuzzy_ratio(&a, &a);
        prop_assert!((0.0..=1.0).contains(&r_ab));
        prop_assert!((r_ab - r_ba).abs() <= 1e-12);
        prop_assert!((r_aa - 1.0).abs() <= 1e-12);
        let padded = format!("  {}  ", a.to_ascii_uppercase());
        prop_assert!((resolve::fuzzy_ratio(&a, &padded) - 1.0).abs() <= 1e-12);
    }

    #[test]
    fn prop_target_resolution_deterministic_order_independent_and_exact(
        raw_devices in prop::collection::vec(
            (room_word_strat(), thing_word_strat(), 1u8..=4u8, safe_kind_strat()),
            2..8
        ),
        query in prop_oneof![
            (room_word_strat(), thing_word_strat()).prop_map(|(r, t)| format!("{r} {t}")),
            (room_word_strat(), thing_word_strat()).prop_map(|(r, t)| format!("the {r} {t} lamp")),
            "\\PC{0,32}",
        ],
        verb in prop::option::of(prop_oneof![Just("on"), Just("off"), Just("brightness"), Just("lock")]),
        fuzzy_tier in any::<bool>(),
    ) {
        let mut entries: Vec<(String, Value)> = Vec::new();
        let mut seen = BTreeSet::new();
        for (room, thing, idx, kind) in raw_devices {
            let key = format!("{room}/{thing}-{idx}");
            if seen.insert(key.clone()) {
                let entity = format!("{kind}.{room}_{thing}_{idx}");
                let label = format!("{room} {thing} {idx}");
                entries.push((key, make_spec(kind, &entity, &label, &[])));
            }
        }
        prop_assume!(!entries.is_empty());

        let home_fwd = build_home(entries.clone(), fuzzy_tier);
        let mut rev_entries = entries.clone();
        rev_entries.reverse();
        let home_rev = build_home(rev_entries, fuzzy_tier);

        // Exact key precedence for every subject in inventory.
        for (key, _) in &entries {
            let (sub, cands, matched, fuzzy) =
                resolve::resolve_subject_full(&home_fwd, key, verb).unwrap();
            prop_assert_eq!(sub.as_deref(), Some(key.as_str()));
            prop_assert!(cands.is_empty());
            prop_assert_eq!(matched, Some("exact"));
            prop_assert!(fuzzy.is_none());
        }

        // Determinism + order independence + structural invariants on arbitrary utterance.
        let (s1, c1, m1, f1) = resolve::resolve_subject_full(&home_fwd, &query, verb).unwrap();
        let (s2, c2, m2, f2) = resolve::resolve_subject_full(&home_fwd, &query, verb).unwrap();
        let (sr, cr, mr, _) = resolve::resolve_subject_full(&home_rev, &query, verb).unwrap();

        prop_assert_eq!(&s1, &s2);
        prop_assert_eq!(&c1, &c2);
        prop_assert_eq!(m1, m2);
        prop_assert_eq!(f1.as_ref().map(|f| &f.pick), f2.as_ref().map(|f| &f.pick));

        prop_assert_eq!(&s1, &sr, "resolution must not depend on subject order");
        prop_assert_eq!(&c1, &cr, "candidate set must not depend on subject order");
        prop_assert_eq!(m1, mr);

        if let Some(ref picked) = s1 {
            prop_assert!(c1.is_empty(), "must never return both subject and candidates");
            prop_assert!(m1.is_some());
            prop_assert!(seen.contains(picked), "resolved unknown subject: {picked}");
        }
        if !c1.is_empty() {
            let mut sorted = c1.clone();
            sorted.sort();
            prop_assert_eq!(&c1, &sorted, "candidates must be sorted");
            for cand in &c1 {
                prop_assert!(seen.contains(cand));
            }
        }
    }

    #[test]
    fn prop_ambiguity_ties_and_locks_fail_closed(
        room in room_word_strat(),
        thing in thing_word_strat(),
        shared_alias in "[a-z]{4,10}",
        kind in prop_oneof![Just("light"), Just("switch")],
        lock_name in "[a-z]{5,10}",
    ) {
        prop_assume!(shared_alias != room && shared_alias != thing);
        let sub_a = format!("{room}/{thing}-1");
        let sub_b = format!("{room}/{thing}-2");
        let lock_sub = format!("{room}/{lock_name}");

        let entries = vec![
            (
                sub_a.clone(),
                make_spec(kind, &format!("{kind}.a"), &format!("{room} {thing} 1"), &[&shared_alias]),
            ),
            (
                sub_b.clone(),
                make_spec(kind, &format!("{kind}.b"), &format!("{room} {thing} 2"), &[&shared_alias]),
            ),
            (
                lock_sub.clone(),
                make_spec("lock", "lock.front", &format!("{room} {lock_name}"), &[]),
            ),
        ];
        let home = build_home(entries, true);

        // 1. Shared alias across two subjects must fail closed (never silently pick one).
        let (alias_sub, _, alias_matched, _) =
            resolve::resolve_subject_full(&home, &shared_alias, Some("on")).unwrap();
        prop_assert_eq!(alias_sub, None, "shared alias must fail closed");
        prop_assert_ne!(alias_matched, Some("alias"));

        // 2. Tied word match across two identical-kind subjects must fail closed with both sorted.
        let phrase = format!("{room} {thing}");
        let (tied_sub, tied_cands, _, _) =
            resolve::resolve_subject_full(&home, &phrase, Some("on")).unwrap();
        prop_assert_eq!(tied_sub, None, "tied subjects must fail closed");
        let mut expected = vec![sub_a.clone(), sub_b.clone()];
        expected.sort();
        prop_assert_eq!(tied_cands, expected);

        // 3. Fuzzy tier must never pick a tie within the 0.06 margin.
        let fuzzy_tie = resolve::fuzzy_subject(&home, &[room.clone(), format!("{thing}x")], &[]).unwrap();
        if let Some(f) = fuzzy_tie {
            prop_assert_eq!(f.pick, None, "fuzzy tie must fail closed");
            prop_assert!(f.candidates.len() >= 2);
        }

        // 4. Fuzzy tier must NEVER resolve a lock subject, even on an exact query string.
        let lock_fuzzy = resolve::fuzzy_subject(&home, &[room.clone(), lock_name], &[]).unwrap();
        if let Some(f) = lock_fuzzy {
            prop_assert_ne!(f.pick.as_deref(), Some(lock_sub.as_str()));
            prop_assert!(!f.candidates.contains(&lock_sub));
        }
    }

    #[test]
    fn prop_group_resolution_safety_and_room_isolation(
        room in room_word_strat(),
        other_room in room_word_strat(),
        thing in thing_word_strat(),
        light_plural in prop_oneof![Just("lights"), Just("lamps"), Just("bulbs")],
        switch_plural in prop_oneof![Just("switches"), Just("plugs"), Just("outlets")],
    ) {
        prop_assume!(room != other_room);
        let l1 = format!("{room}/{thing}-1");
        let l2 = format!("{room}/{thing}-2");
        let sw1 = format!("{room}/{thing}-plug-1");
        let sw2 = format!("{room}/{thing}-plug-2");
        let other_l = format!("{other_room}/{thing}-1");

        let entries = vec![
            (l1.clone(), make_spec("light", "light.l1", &format!("{room} {thing} 1"), &[])),
            (l2.clone(), make_spec("light", "light.l2", &format!("{room} {thing} 2"), &[])),
            (sw1.clone(), make_spec("switch", "switch.s1", &format!("{room} {thing} plug 1"), &[])),
            (sw2.clone(), make_spec("switch", "switch.s2", &format!("{room} {thing} plug 2"), &[])),
            (other_l.clone(), make_spec("light", "light.o1", &format!("{other_room} {thing} 1"), &[])),
        ];
        let home = build_home(entries.clone(), false);
        let mut rev = entries;
        rev.reverse();
        let home_rev = build_home(rev, false);

        // Light plural words MUST NEVER include any switch subject.
        let q_room_lights = format!("{room} {light_plural}");
        let (lbl, kind, members) = resolve::resolve_group(&home, &q_room_lights, None).unwrap();
        let (lbl_r, kind_r, members_r) = resolve::resolve_group(&home_rev, &q_room_lights, None).unwrap();
        prop_assert_eq!((&lbl, kind, &members), (&lbl_r, kind_r, &members_r));
        prop_assert_eq!(kind, Some("light"));
        prop_assert!(!members.contains(&sw1) && !members.contains(&sw2));
        prop_assert!(!members.contains(&other_l));
        let mut sorted = members.clone();
        sorted.sort();
        prop_assert_eq!(members, sorted);

        // Thing-plural with light word MUST NEVER reach switches either.
        let q_thing_lights = format!("{room} {thing} {light_plural}");
        let (_, _, thing_members) = resolve::resolve_group(&home, &q_thing_lights, None).unwrap();
        prop_assert!(!thing_members.contains(&sw1) && !thing_members.contains(&sw2));

        // Thing-plural with NO room and NO default_room MUST NEVER leak across the whole house.
        let q_no_room = format!("{thing} {switch_plural}");
        let (nl, nk, nm) = resolve::resolve_group(&home, &q_no_room, None).unwrap();
        prop_assert_eq!(nl, None);
        prop_assert_eq!(nk, None);
        prop_assert!(nm.is_empty());

        // Same thing-plural WITH default_room stays scoped to default_room only.
        let (_, _, scoped) = resolve::resolve_group(&home, &q_no_room, Some(&room)).unwrap();
        let room_prefix = format!("{room}/");
        for m in &scoped {
            prop_assert!(m.starts_with(&room_prefix));
        }
    }
}
