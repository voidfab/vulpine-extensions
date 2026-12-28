//! The common ways a request misses: a room's ceiling lights with the thing word before the room ("overhead
//! living room lights"), a room's speaker by a misheard brand ("solo speaker"), and a kind the room has none of.
use vulpine_home::pyjson;
use vulpine_home::resolve::{
    resolve_group, resolve_subject_full, unmapped_kind_in_room, unmapped_note,
};

fn home() -> pyjson::Value {
    let body = br#"{"subjects": {
        "den/player": {"kind": "media_player", "label": "Den player"},
        "den/lamp": {"kind": "light", "label": "Den lamp"},
        "lounge/downlight-1": {"kind": "light", "label": "Lounge downlight 1"},
        "lounge/downlight-2": {"kind": "light", "label": "Lounge downlight 2"},
        "lounge/downlight-3": {"kind": "light", "label": "Lounge downlight 3"},
        "lounge/floor-lamp": {"kind": "light", "label": "Lounge floor lamp"},
        "living-room/player": {"kind": "media_player", "label": "Living room player"},
        "hall/plug": {"kind": "switch", "label": "Hall plug"}
    }}"#;
    pyjson::loads_bytes(body).expect("fixture json")
}

fn group(text: &str) -> Vec<String> {
    resolve_group(&home(), text, None).expect("resolves").2
}

#[test]
fn a_thing_word_before_the_room_still_finds_the_rooms_group() {
    // Mined 3x: the thing word came first and the room was never read, so no group and no subject.
    let downlights = [
        "lounge/downlight-1",
        "lounge/downlight-2",
        "lounge/downlight-3",
    ];
    assert_eq!(group("downlight lounge lights"), downlights);
    assert_eq!(group("the downlight lounge lights"), downlights);
}

#[test]
fn overhead_and_ceiling_mean_the_downlights() {
    let downlights = [
        "lounge/downlight-1",
        "lounge/downlight-2",
        "lounge/downlight-3",
    ];
    for text in [
        "overhead lounge lights",
        "lounge overhead lights",
        "lounge ceiling lights",
        "ceiling lights in the lounge",
    ] {
        assert_eq!(group(text), downlights, "{text}");
    }
    // A plain room plural still takes every light of the room, the lamp too.
    assert_eq!(group("lounge lights").len(), 4);
}

#[test]
fn a_misheard_brand_beside_a_kind_and_a_room_names_the_rooms_speaker() {
    for text in ["living room solo speaker", "living-room solo speaker"] {
        let (subject, candidates, _, _) =
            resolve_subject_full(&home(), text, Some("volume")).expect("resolves");
        assert_eq!(
            subject.as_deref(),
            Some("living-room/player"),
            "{text}: {candidates:?}"
        );
    }
}

#[test]
fn a_kind_the_named_room_has_none_of_is_said_plainly() {
    assert_eq!(
        unmapped_kind_in_room(&home(), "hall light").expect("resolves"),
        Some(("hall".to_string(), "light"))
    );
    assert_eq!(
        unmapped_kind_in_room(&home(), "the living room lights").expect("resolves"),
        Some(("living-room".to_string(), "light"))
    );
    // The room has one: no such line.
    assert_eq!(
        unmapped_kind_in_room(&home(), "den lamp").expect("resolves"),
        None
    );
    // No room named, or no kind named: no such line.
    assert_eq!(
        unmapped_kind_in_room(&home(), "attic light").expect("resolves"),
        None
    );
    assert_eq!(
        unmapped_kind_in_room(&home(), "hall gizmo").expect("resolves"),
        None
    );
    // The words the refusal appends.
    assert_eq!(
        unmapped_note(&home(), "hall light").expect("resolves"),
        ": the home map has no light in hall; it may exist in Home Assistant but is not mapped"
    );
    assert_eq!(unmapped_note(&home(), "den lamp").expect("resolves"), "");
}
