//! A room speaker's ceiling for `volume` on a `media_player` subject.
//!
//! The ceiling lives with the room speakers, in roomctl's rooms file (`$VULPINE_ROOMS_FILE`, else `rooms.json` under the
//! config root): a target whose `entity` (or `ha_entity`) is the subject's Home Assistant entity carries
//! `max_volume` (default [`MAX_VOLUME`]); the lowest wins when several rows name the entity. A volume over it is
//! refused with the words the brain speaks ("the living room speaker is capped at 50"). An entity no row names is not a
//! room speaker and has no ceiling here; no rooms file, no ceiling.

use std::path::Path;

use vulpine_helper_support::roots::{self, Root};

use crate::pyjson::{self, lossy, Value};
use crate::Ctx;

/// The ceiling of a rooms-file row that names no `max_volume` (roomctl's `clip_volume::MAX_VOLUME`).
pub const MAX_VOLUME: i64 = 50;

fn whole(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Int(n) => n
            .parse::<i128>()
            .ok()
            .map(|x| i64::try_from(x.clamp(0, 100)).unwrap_or(0)),
        Value::Float(f) if f.is_finite() => Some((f.trunc().clamp(0.0, 100.0)) as i64),
        _ => None,
    }
}

fn named(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Str(t) => Some(lossy(t)),
        _ => None,
    }
}

fn norm_entity(entity: &str) -> String {
    entity.trim().to_ascii_lowercase()
}

/// The room and its ceiling for `entity`, from the rooms file's targets; None when no row names it.
pub fn ceiling_for(rooms: &Value, entity: &str) -> Option<(String, i64)> {
    let Some(Value::Dict(targets)) = rooms.get("targets") else {
        return None;
    };
    let needle = norm_entity(entity);
    if needle.is_empty() {
        return None;
    }
    targets
        .iter()
        .filter(|(_, row)| {
            ["entity", "ha_entity"]
                .iter()
                .any(|k| named(row.get(k)).is_some_and(|e| norm_entity(&e) == needle))
        })
        .map(|(room, row)| {
            let max = whole(row.get("max_volume")).map_or(MAX_VOLUME, |m| m.clamp(0, 100));
            (lossy(room), max)
        })
        .min_by_key(|(_, max)| *max)
}

/// "the living room speaker" for the row `living-room-ha` (the `-ha` twin of a room is the same speaker).
pub fn speaker_words(room: &str) -> String {
    let room = room.strip_suffix("-ha").unwrap_or(room);
    format!("the {} speaker", room.replace(['-', '_'], " "))
}

/// The refusal words and the ceiling when `volume` (0..=100) is over `entity`'s ceiling (or non-finite).
pub fn over_in(rooms: Option<&Value>, entity: &str, volume: f64) -> Option<(String, i64)> {
    let (room, max) = ceiling_for(rooms?, entity)?;
    (!volume.is_finite() || volume > max as f64)
        .then(|| (format!("{} is capped at {max}", speaker_words(&room)), max))
}

/// The rooms file homectl reads the ceilings from.
pub fn rooms_file(ctx: &mut Ctx) -> String {
    match ctx.env("VULPINE_ROOMS_FILE") {
        Some(p) if !p.is_empty() => crate::home::pure_path(&ctx.expanduser(&p)),
        _ => roots::path_in(Path::new(&ctx.home_dir), Root::Config, "rooms.json")
            .to_string_lossy()
            .into_owned(),
    }
}

/// [`over_in`] with the rooms file read (missing or not JSON: no ceiling).
pub fn over(ctx: &mut Ctx, entity: &str, volume: f64) -> Option<(String, i64)> {
    let path = rooms_file(ctx);
    let rooms = crate::home::read_text(&path)
        .ok()
        .and_then(|text| pyjson::loads(&text).ok());
    over_in(rooms.as_ref(), entity, volume)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rooms() -> Value {
        pyjson::loads(&pyjson::str_of(
            r#"{"targets": {
                "living-room": {"driver": "sonos_clip", "host": "192.0.2.212", "ha_entity": "media_player.living_room", "max_volume": 40},
                "living-room-ha": {"driver": "ha", "entity": "media_player.living_room"},
                "kitchen-ha": {"driver": "ha", "entity": "media_player.dining_room"},
                "office-ha": {"driver": "ha", "entity": "media_player.office_receiver", "max_volume": 70}}}"#,
        ))
        .unwrap()
    }

    #[test]
    fn a_volume_over_the_speakers_ceiling_is_refused_in_words() {
        let rooms = rooms();
        assert_eq!(
            over_in(Some(&rooms), "media_player.living_room", 80.0),
            Some(("the living room speaker is capped at 40".to_string(), 40)),
            "the lowest of the rows naming the entity"
        );
        assert_eq!(
            over_in(Some(&rooms), "media_player.living_room", 40.0),
            None
        );
        assert_eq!(
            over_in(Some(&rooms), "media_player.dining_room", 51.0),
            Some(("the kitchen speaker is capped at 50".to_string(), 50)),
            "the default ceiling"
        );
        assert_eq!(
            over_in(Some(&rooms), "media_player.office_receiver", 65.0),
            None
        );
        assert_eq!(
            over_in(Some(&rooms), "media_player.tv", 95.0),
            None,
            "not a room speaker"
        );
        assert_eq!(
            over_in(None, "media_player.living_room", 95.0),
            None,
            "no rooms file"
        );
    }
}
