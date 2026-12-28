//! A TV's own light or settings never settle on a house subject.
use vulpine_home::pyjson;
use vulpine_home::resolve::resolve_subject_full;
use vulpine_home::tv_feature::{map_owns, tv_feature_ask};

fn home() -> pyjson::Value {
    let body = br#"{"subjects": {
        "living-room/tv": {"kind": "media_player", "label": "Living room TV"},
        "living-room/lamp": {"kind": "light", "label": "Living room lamp"},
        "den/lights": {"kind": "light", "label": "Den lights"},
        "bedroom/tv": {"kind": "media_player", "label": "Bedroom TV"},
        "bedroom/tv-backlight": {"kind": "light", "label": "Bedroom TV backlight strip"}
    }}"#;
    pyjson::loads_bytes(body).expect("fixture json")
}

#[test]
fn a_tv_and_one_of_its_features_is_a_tv_feature_ask() {
    for (text, feature) in [
        ("Living room TV's night light", "night"),
        ("the living room TV night light", "night"),
        ("living room tv backlight", "backlight"),
        ("TV ambient light", "ambient"),
        ("the television's picture mode", "picture"),
        ("bedroom tv standby light", "standby"),
        ("living room TV auto dimming", "dimming"),
        ("bedroom TV light sensor", "sensor"),
    ] {
        assert_eq!(tv_feature_ask(text), Some(feature), "{text}");
    }
}

#[test]
fn plain_house_asks_and_plain_tv_asks_are_not() {
    for text in [
        "den lights",
        "the hall light",
        "living room lamp",
        "living room TV",
        "the TV at night",
        "TV lamp",
        "night light in the den",
    ] {
        assert_eq!(tv_feature_ask(text), None, "{text}");
    }
}

#[test]
fn the_map_owns_a_name_it_carries_and_does_not_own_a_kind_narrowed_guess() {
    // The operator mapped a TV backlight strip: every word is in the map, so the act goes ahead.
    let (subject, _, matched, _) =
        resolve_subject_full(&home(), "bedroom TV backlight", Some("off")).expect("resolves");
    assert_eq!(subject.as_deref(), Some("bedroom/tv-backlight"));
    assert!(map_owns(matched));
    // No subject carries "night": whatever the resolver guesses, it is not the map's word for it.
    let (_, _, matched, _) =
        resolve_subject_full(&home(), "living room TV night light", Some("off")).expect("resolves");
    assert!(!map_owns(matched), "{matched:?}");
}
