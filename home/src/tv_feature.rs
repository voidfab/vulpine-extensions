//! A TV's own light, backlight or settings are not a house subject.
//!
//! The words "turn off the TV's night light" carry a kind word (`light`) and a TV word (`tv`), so the resolver's
//! kind tiers can settle them on a real lamp of the room (a media player and a light both count). A tool
//! description did not stop a model from asking for it, so this is the executor's own check: the phrase names a TV and one of the
//! TV's features, and the map owns those words (an exact, alias, room-thing or all-words match: a "TV backlight"
//! strip the operator mapped) or it does not. When it does not, the act refuses `unknown_subject` before anything is
//! switched. Reads (`status`) stay on the resolver's path: they change nothing.

/// The features a TV has that no house subject is: its own ambient or night light, backlight, picture settings,
/// sleep timer, standby light, auto dimming and light sensor.
const FEATURE_WORDS: [&str; 11] = [
    "backlight",
    "ambient",
    "picture",
    "standby",
    "sleep",
    "nightlight",
    "dimming",
    "sensor",
    "eco",
    "brightness",
    "night",
];

const TV_WORDS: [&str; 2] = ["tv", "television"];

/// The TV feature a phrase asks for ("backlight", "night light"), when it names a TV and one.
pub fn tv_feature_ask(raw: &str) -> Option<&'static str> {
    let lowered = raw
        .to_lowercase()
        .replace("\u{2019}s", "")
        .replace("'s", "");
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if !words.iter().any(|w| TV_WORDS.contains(w)) {
        return None;
    }
    // "night" asks for the TV's night light only beside "light"; "night" alone is a time ("the TV at night").
    FEATURE_WORDS.iter().copied().find(|f| {
        words.contains(f)
            && (*f != "night" || words.contains(&"light") || words.contains(&"lights"))
    })
}

/// Whether the map itself owns the words: the resolver settled them on a subject by name, alias or every word.
pub fn map_owns(matched: Option<&str>) -> bool {
    matches!(
        matched,
        Some("exact" | "alias" | "room_thing" | "all_words")
    )
}

/// The refusal's fields for `act_one` (reason `unknown_subject`, no candidates), when the phrase asks for a TV's own
/// feature and the map does not own those words.
pub(crate) fn refusal(
    subject_text: &str,
    matched: Option<&str>,
) -> Option<Vec<(&'static str, crate::pyjson::Value)>> {
    let feature = tv_feature_ask(subject_text).filter(|_| !map_owns(matched))?;
    let error = format!(
        "unknown subject {}: a TV's own {feature} is not in the house map (the TV's tool has no such control)",
        crate::py::repr(subject_text)
    );
    Some(vec![
        ("subject", crate::py::s(subject_text)),
        ("error", crate::py::s(&error)),
        ("reason", crate::py::s("unknown_subject")),
        ("candidates", crate::py::list_s::<String>(&[])),
    ])
}
