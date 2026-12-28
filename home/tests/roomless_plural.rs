//! A bare plural group ("the lights") that names no room, in a house where more than one room holds
//! a match, is a refusal the brain asks from (`ambiguous_subject`, the room names), never a guess.
use vulpine_home::pyjson;
use vulpine_home::resolve::roomless_plural;

fn house() -> pyjson::Value {
    pyjson::loads_bytes(
        br#"{"subjects": {
        "kitchen/light": {"kind": "light", "label": "Kitchen light"},
        "kitchen/player": {"kind": "media_player", "label": "Kitchen player"},
        "living-room/lamp": {"kind": "light", "label": "Living room lamp"},
        "living-room/ceiling": {"kind": "light", "label": "Living room ceiling light"},
        "living-room/player": {"kind": "media_player", "label": "Living room player"},
        "office/light": {"kind": "light", "label": "Office light"},
        "hall/plug": {"kind": "switch", "label": "Hall plug"}
    }}"#,
    )
    .expect("fixture json")
}

fn one_room() -> pyjson::Value {
    pyjson::loads_bytes(
        br#"{"subjects": {
        "den/lamp": {"kind": "light", "label": "Den lamp"},
        "den/light": {"kind": "light", "label": "Den light"}
    }}"#,
    )
    .expect("fixture json")
}

fn rooms(text: &str, room: Option<&str>) -> Option<Vec<String>> {
    roomless_plural(&house(), text, room)
        .expect("resolves")
        .map(|r| r.rooms)
}

#[test]
fn a_bare_plural_with_lights_in_several_rooms_lists_the_rooms() {
    for text in ["lights", "the lights", "the lamps", "Lights"] {
        assert_eq!(
            rooms(text, None),
            Some(vec![
                "kitchen".to_string(),
                "living-room".to_string(),
                "office".to_string()
            ]),
            "{text}"
        );
    }
}

#[test]
fn a_named_room_is_not_roomless() {
    for text in [
        "kitchen lights",
        "the living room lights",
        "lights in the office",
    ] {
        assert_eq!(rooms(text, None), None, "{text}");
    }
}

#[test]
fn an_explicit_all_or_every_is_left_alone() {
    for text in [
        "all the lights",
        "all lights",
        "every light",
        "every lights",
        "the lights in the whole house",
    ] {
        assert_eq!(rooms(text, None), None, "{text}");
    }
}

#[test]
fn a_known_presence_room_scopes_instead_of_asking() {
    assert_eq!(rooms("the lights", Some("kitchen")), None);
}

#[test]
fn a_single_room_home_is_left_alone() {
    assert_eq!(
        roomless_plural(&one_room(), "the lights", None)
            .expect("resolves")
            .map(|r| r.rooms),
        None
    );
}

#[test]
fn only_the_kind_asked_for_counts() {
    // Players sit in two rooms, switches in one: the speakers are ambiguous, the plugs are not.
    assert_eq!(
        rooms("the speakers", None),
        Some(vec!["kitchen".to_string(), "living-room".to_string()])
    );
    assert_eq!(rooms("the plugs", None), None);
}

#[test]
fn a_singular_or_a_non_group_phrase_is_not_a_roomless_plural() {
    for text in ["the light", "office light", "volume", "lights lights"] {
        assert_eq!(rooms(text, None), None, "{text}");
    }
}
