//! A camera named loosely still resolves.
use vulpine_home::pyjson::{self, Value};
use vulpine_vision::camera::{camera_rows, resolve_camera};

fn rows() -> Vec<Value> {
    let map = pyjson::loads_bytes(
        br#"{"frigate": {"cameras": {
            "cam_a": {"subject": "camera-1", "place": "back yard", "room": "back-yard"},
            "cam_b": {"subject": "camera-2", "place": "den", "room": "den"},
            "cam_c": {"subject": "camera-3", "place": "den", "room": "den"},
            "cam_d": {"subject": "camera-4", "room": "upstairs-landing", "label": "Upper hall"}
        }}}"#,
    )
    .expect("fixture json");
    camera_rows(&map).expect("rows")
}

fn picked(
    rows: &[Value],
    camera: Option<&str>,
    place: Option<&str>,
    subject: Option<&str>,
) -> Option<String> {
    resolve_camera(rows, camera, place, subject)
        .expect("resolves")
        .and_then(|p| match p.row.get("camera") {
            Some(Value::Str(name)) => Some(pyjson::lossy(name)),
            _ => None,
        })
}

#[test]
fn a_room_written_loosely_finds_its_camera() {
    let rows = rows();
    for place in [
        "Den",
        "the den camera",
        "den cam",
        "Den's camera",
        "back-yard",
        "backyard",
        "the backyard camera",
        "upstairs landing",
        "upstairs-landing",
        "Upper hall camera",
        "landing",
    ] {
        assert!(
            picked(&rows, None, Some(place), None).is_some(),
            "place {place:?}"
        );
    }
    assert_eq!(
        picked(&rows, None, Some("den's camera"), None).as_deref(),
        Some("cam_b")
    );
    assert_eq!(
        picked(&rows, None, Some("backyard"), None).as_deref(),
        Some("cam_a")
    );
}

#[test]
fn the_same_words_work_as_the_camera_or_subject_argument() {
    let rows = rows();
    assert_eq!(
        picked(&rows, Some("the den camera"), None, None).as_deref(),
        Some("cam_b")
    );
    assert_eq!(
        picked(&rows, None, None, Some("den/camera")).as_deref(),
        Some("cam_b")
    );
}

#[test]
fn a_word_two_places_share_is_not_guessed() {
    let rows = rows();
    // "yard" is only the back yard here, but "camera" alone names no place.
    assert_eq!(picked(&rows, None, Some("camera"), None), None);
    assert_eq!(picked(&rows, None, Some("kitchen"), None), None);
}
