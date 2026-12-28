//! What a Sonos player was doing when
//! a clip loaded, read over the same local websocket before `loadAudioClip`, so the receipt says which state each speak
//! hit (`volume_state`) and a per-state offset can apply (`clip_volume::State`).
//!
//! The group and its playback state come from the `getGroups` answer the player is resolved from; one more call,
//! `playbackMetadata:1 getMetadataStatus`, names the source (`linein.homeTheater.hdmi` is the TV input). It is made
//! only for a home-theatre player (`HT_PLAYBACK`) or a target with a per-state offset; a failed read is no state.

use crate::clip_volume::State;
use crate::pyjson::{lossy, Value};
use crate::{obj, py_str, s};

/// The group a resolved player is in, as the `getGroups` answer names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub id: Value,
    pub playback: Option<String>,
}

fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Str(t) => Some(lossy(t)),
        _ => None,
    }
}

/// The group of `player` in a `getGroups` answer's data, None when no group lists it.
pub fn group_of(data: &Value, player: &Value) -> Option<Group> {
    let Value::List(groups) = data.get("groups")? else {
        return None;
    };
    let want = py_str(player);
    groups.iter().find_map(|g| {
        let Value::List(ids) = g.get("playerIds")? else {
            return None;
        };
        ids.iter().any(|id| py_str(id) == want).then(|| Group {
            id: g.get("id").cloned().unwrap_or(Value::Null),
            playback: text(g.get("playbackState")),
        })
    })
}

/// The `getMetadataStatus` command for `group`.
pub fn metadata_ask(group: &Group) -> Value {
    obj(vec![
        ("namespace", s("playbackMetadata:1")),
        ("command", s("getMetadataStatus")),
        ("groupId", group.id.clone()),
    ])
}

/// The container type in a `getMetadataStatus` answer (`[header, {container: {type}}]`).
pub fn container_type(answer: Option<&Value>) -> Option<String> {
    let Value::List(items) = answer? else {
        return None;
    };
    text(items.get(1)?.get("container")?.get("type"))
}

/// The player's state: the metadata read through `ask` (None when it failed), then the group's playback state.
pub fn read(group: Option<&Group>, ask: impl FnOnce(Value) -> Option<Value>) -> Option<State> {
    let group = group?;
    let answer = ask(metadata_ask(group))?;
    let ok = match &answer {
        Value::List(items) => items
            .first()
            .and_then(|h| h.get("success"))
            .is_some_and(|v| v.truthy()),
        _ => false,
    };
    let kind = if ok {
        container_type(Some(&answer))
    } else {
        None
    };
    Some(State::of_sonos(group.playback.as_deref(), kind.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> Value {
        crate::pyjson::loads(&crate::pyjson::str_of(text)).unwrap()
    }

    #[test]
    fn the_group_and_the_tv_source_are_read_from_the_answers() {
        let groups = json(
            r#"{"groups": [{"id": "G1", "playerIds": ["P0"], "playbackState": "PLAYBACK_STATE_IDLE"},
                {"id": "G2", "playerIds": ["P1", "P2"], "playbackState": "PLAYBACK_STATE_PLAYING"}]}"#,
        );
        let group = group_of(&groups, &s("P2")).expect("P2's group");
        assert_eq!(group.playback.as_deref(), Some("PLAYBACK_STATE_PLAYING"));
        assert_eq!(group_of(&groups, &s("P9")), None);
        assert_eq!(group_of(&json("{}"), &s("P2")), None);
        assert_eq!(
            crate::pyjson::dumps(&metadata_ask(&group), None),
            r#"{"namespace": "playbackMetadata:1", "command": "getMetadataStatus", "groupId": "G2"}"#
        );
        let tv = json(
            r#"[{"success": true}, {"container": {"name": "TV Audio", "type": "linein.homeTheater.hdmi"}}]"#,
        );
        assert_eq!(read(Some(&group), |_| Some(tv.clone())), Some(State::Tv));
        let none = json(r#"[{"success": true}, {"container": {"images": []}}]"#);
        let idle = group_of(&groups, &s("P0")).expect("P0's group");
        assert_eq!(read(Some(&idle), |_| Some(none.clone())), Some(State::Idle));
        assert_eq!(
            read(Some(&group), |_| Some(none.clone())),
            Some(State::Music)
        );
        assert_eq!(
            read(Some(&group), |_| None),
            None,
            "a failed read is no state"
        );
        assert_eq!(
            read(None, |_| Some(tv.clone())),
            None,
            "an unresolved group is no state"
        );
    }
}
