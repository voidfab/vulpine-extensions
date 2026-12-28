//! The subject resolver forgives how a brain writes a thing's name, and a miss names the closest real subjects.
//! A model asks for "living-room TV" or "living-room Samsung TV" where the map names the room's TV as its player.
use vulpine_home::pyjson;
use vulpine_home::resolve::resolve_subject_full;

fn home() -> pyjson::Value {
    let body = br#"{"subjects": {
        "den/player": {"kind": "media_player", "label": "Den player"},
        "den/lamp": {"kind": "light", "label": "Den lamp"},
        "study/receiver": {"kind": "media_player", "label": "Study receiver"},
        "study/light": {"kind": "light", "label": "Study light"}
    }}"#;
    pyjson::loads_bytes(body).expect("fixture json")
}

fn resolve(text: &str) -> (Option<String>, Vec<String>, Option<&'static str>) {
    let (subject, candidates, matched, _fuzzy) =
        resolve_subject_full(&home(), text, Some("off")).expect("resolves");
    (subject, candidates, matched)
}

#[test]
fn a_tv_word_names_the_rooms_player() {
    for text in ["den TV", "den television", "the TV in the den", "TV den"] {
        let (subject, _, _) = resolve(text);
        assert_eq!(subject.as_deref(), Some("den/player"), "{text}");
    }
}

#[test]
fn a_hyphenated_room_reads_like_a_spoken_one() {
    for text in ["den-TV", "study-receiver", "Den-Lamp"] {
        let (subject, _, _) = resolve(text);
        assert!(subject.is_some(), "{text}");
    }
}

#[test]
fn a_brand_word_the_map_never_names_is_dropped_when_a_kind_and_a_room_narrow_it() {
    for text in ["den Samsung TV", "den-Samsung-TV", "study Sonos receiver"] {
        let (subject, candidates, matched) = resolve(text);
        assert!(subject.is_some(), "{text}: candidates {candidates:?}");
        assert_eq!(
            matched.map(vulpine_home::resolve::tier_of),
            Some(3),
            "{text}"
        );
    }
}

#[test]
fn a_miss_always_lists_the_closest_real_subjects() {
    // No room, a kind word: every player is offered, no lamp is.
    let (subject, candidates, _) = resolve("Samsung TV");
    assert_eq!(subject, None);
    assert_eq!(candidates, ["den/player", "study/receiver"]);
    // An unknown room with a kind word: the players again.
    let (subject, candidates, _) = resolve("attic television");
    assert_eq!(subject, None);
    assert_eq!(candidates, ["den/player", "study/receiver"]);
    // No kind word at all: something near, never an empty list.
    let (subject, candidates, _) = resolve("den gizmo");
    assert_eq!(subject, None);
    assert!(
        !candidates.is_empty() && candidates.iter().all(|c| c.starts_with("den/")),
        "{candidates:?}"
    );
}

#[test]
fn an_unrelated_phrase_still_refuses_with_a_bounded_list() {
    let (subject, candidates, _) = resolve("zzzz qqqq");
    assert_eq!(subject, None);
    assert!(candidates.len() <= 8, "{candidates:?}");
}
