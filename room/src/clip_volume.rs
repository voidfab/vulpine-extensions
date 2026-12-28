//! An announcement's volume follows the speaker.
//!
//! A Sonos audio clip plays at its own volume, never the player's, so a clip at 25 is lost under a TV that plays far louder
//! through the same speaker. A speak with no `--volume` plays at the player's current volume when that
//! is higher than the room's clip volume (not when the player is muted or its volume is fixed). In quiet hours
//! (`--quiet`, which the gateway passes inside `[announcements] quiet_hours`) the volume is capped at the target's
//! `quiet_volume`, by default the room's clip volume, so a night line never follows a loud evening. An explicit
//! `--volume` is played as asked, under the same cap. Other drivers get the cap; only `sonos_clip` reads the player.
//!
//! Every volume a room speak plays at is held under the target's `max_volume` (default [`MAX_VOLUME`]). A
//! followed player or a rooms-file volume above it is clamped (`volume_source: ceiling`); an asked `--volume` above
//! it is refused before anything renders ([`asked`]: "the living room speaker is capped at 50").
//!
//! A soundbar plays a clip loud enough over its TV input (the clip ducks the TV, both on the home-theater
//! render) and far too quietly when the TV is off. So a target may lift the room or followed volume by a
//! per-state offset: `clip_offset_tv`, `clip_offset_music`, `clip_offset_idle`, else `clip_offset` (the state the
//! player was in when the clip loaded, [`State`]; `roomctl calibrate` proposes the numbers). An asked volume gets
//! no offset: it is played as asked.

use crate::pyjson::Value;
use crate::{get, get_or, obj, py_int_of, s, set, R};

/// The ceiling of a target that names no `max_volume`.
pub const MAX_VOLUME: i64 = 50;
/// The most a per-state offset may lift or lower a clip.
const OFFSET_MAX: i64 = 50;

/// What the player was doing when the clip loaded (Sonos: the group's playback state and its source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The home-theatre input (HDMI / optical): the clip is mixed into the TV's render and ducks it.
    Tv,
    /// Another source playing (music, AirPlay, a radio stream).
    Music,
    /// Nothing playing.
    Idle,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Tv => "tv",
            State::Music => "music",
            State::Idle => "idle",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [State::Tv, State::Music, State::Idle]
            .into_iter()
            .find(|s| s.word() == word)
    }

    /// The state from a Sonos group's `playbackState` and its `getMetadataStatus` container type.
    pub fn of_sonos(playback: Option<&str>, container_type: Option<&str>) -> Self {
        if container_type.is_some_and(|t| t.starts_with("linein.homeTheater")) {
            return State::Tv;
        }
        match playback {
            Some("PLAYBACK_STATE_PLAYING" | "PLAYBACK_STATE_BUFFERING") => State::Music,
            _ => State::Idle,
        }
    }
}

/// How a room speak's volume is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipVolume {
    /// The room's clip volume, or the explicit `--volume`.
    pub base: i64,
    /// `--volume` was given: the player is not followed.
    pub explicit: bool,
    /// Inside quiet hours: the volume is capped at `quiet_cap` (the base plus the offset when the row names none).
    pub quiet: bool,
    pub quiet_cap: Option<i64>,
    /// The target's ceiling (`max_volume`, default [`MAX_VOLUME`]).
    pub max: i64,
    /// `clip_offset`, and the per-state `clip_offset_tv` / `_music` / `_idle` that override it.
    pub offset: i64,
    pub offset_tv: Option<i64>,
    pub offset_music: Option<i64>,
    pub offset_idle: Option<i64>,
}

/// One pick: the volume played, where it came from, and the offset it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    pub volume: i64,
    pub source: &'static str,
    pub offset: i64,
}

/// The target as `speak` / `play` drive it: `--volume` and `--quiet` folded in (`volume_explicit`, `quiet`).
pub fn with_volume(target: &Value, volume: Option<i64>, quiet: bool) -> Value {
    let mut t = target.clone();
    if let Some(v) = volume {
        set(&mut t, "volume", Value::int(v));
        set(&mut t, "volume_explicit", Value::Bool(true));
    }
    if quiet {
        set(&mut t, "quiet", Value::Bool(true));
    }
    t
}

/// `--base-volume` sets the target's base volume without marking it explicit,
/// so a louder active player and per-state offsets still apply.
pub fn with_base_volume(target: &Value, base_volume: Option<i64>, quiet: bool) -> Value {
    let mut t = target.clone();
    if let Some(v) = base_volume {
        set(&mut t, "volume", Value::int(v));
    }
    if quiet {
        set(&mut t, "quiet", Value::Bool(true));
    }
    t
}

/// A whole number the rooms file gives for `key` (an int, or a float rounded toward zero), None when absent.
fn whole(target: &Value, key: &str) -> Option<i64> {
    match target.get(key)? {
        Value::Int(n) => n.parse::<i64>().ok(),
        Value::Float(f) if f.is_finite() => Some(f.trunc() as i64),
        _ => None,
    }
}

/// The target's ceiling: its `max_volume` (0..=100), else [`MAX_VOLUME`].
pub fn max_volume(target: &Value) -> i64 {
    whole(target, "max_volume").map_or(MAX_VOLUME, |m| m.clamp(0, 100))
}

/// How a person hears a room's name in a refusal: `living-room` is "the living room speaker".
pub fn speaker_words(room: &str) -> String {
    format!("the {} speaker", room.replace(['-', '_'], " "))
}

/// The refusal of an asked volume over the room's ceiling, in the words the brain speaks.
pub fn over_ceiling(room: &str, asked: i64, max: i64) -> Value {
    obj(vec![
        ("ok", Value::Bool(false)),
        ("room", s(room)),
        (
            "error",
            s(&format!("{} is capped at {max}", speaker_words(room))),
        ),
        ("reason", s("volume_ceiling")),
        ("volume_asked", Value::int(asked)),
        ("max_volume", Value::int(max)),
    ])
}

/// [`with_volume`], or the refusal when the asked `--volume` is over the target's ceiling.
#[cfg(test)]
pub fn asked(room: &str, target: &Value, volume: Option<i64>, quiet: bool) -> Result<Value, Value> {
    let max = max_volume(target);
    match volume {
        Some(v) if v > max => Err(over_ceiling(room, v, max)),
        _ => Ok(with_volume(target, volume, quiet)),
    }
}

/// Resolve `--volume`, `--base-volume`, `--clamp-volume`, and `--quiet`.
/// An explicit `--volume` over `max_volume` is refused unless `clamp_volume` is set (in which case
/// `ClipVolume::pick_in` clamps it to the ceiling with `volume_source: "ceiling"`). `--base-volume`
/// sets the room's base level while still following a louder active player and per-state offsets.
pub fn resolve(
    room: &str,
    target: &Value,
    volume: Option<i64>,
    base_volume: Option<i64>,
    clamp_volume: bool,
    quiet: bool,
) -> Result<Value, Value> {
    if let Some(v) = volume {
        let max = max_volume(target);
        if v > max && !clamp_volume {
            return Err(over_ceiling(room, v, max));
        }
        return Ok(with_volume(target, Some(v), quiet));
    }
    Ok(with_base_volume(target, base_volume, quiet))
}

impl ClipVolume {
    pub fn from_target(target: &Value) -> R<Self> {
        let base = py_int_of(&get_or(target, "volume", Value::int(25))?)?;
        let flag = |key: &str| -> R<bool> { Ok(get(target, key)?.is_some_and(|v| v.truthy())) };
        let quiet_cap = match get(target, "quiet_volume")? {
            Some(v) => Some(py_int_of(&v)?),
            None => None,
        };
        let offset = |key: &str| whole(target, key).map(|o| o.clamp(-OFFSET_MAX, OFFSET_MAX));
        Ok(ClipVolume {
            base,
            explicit: flag("volume_explicit")?,
            quiet: flag("quiet")?,
            quiet_cap,
            max: max_volume(target),
            offset: offset("clip_offset").unwrap_or(0),
            offset_tv: offset("clip_offset_tv"),
            offset_music: offset("clip_offset_music"),
            offset_idle: offset("clip_offset_idle"),
        })
    }

    /// A per-state offset is configured: the player's state is worth reading before the clip loads.
    pub fn wants_state(&self) -> bool {
        self.offset_tv.is_some() || self.offset_music.is_some() || self.offset_idle.is_some()
    }

    /// The offset a room or followed volume gets in `state` (None: the state was not read).
    pub fn offset_in(&self, state: Option<State>) -> i64 {
        let named = match state {
            Some(State::Tv) => self.offset_tv,
            Some(State::Music) => self.offset_music,
            Some(State::Idle) => self.offset_idle,
            None => None,
        };
        named.unwrap_or(self.offset)
    }

    /// The volume to play at, given the player's (volume, muted, fixed) when it was read, and where it came from.
    pub fn pick(&self, player: Option<(i64, bool, bool)>) -> (i64, &'static str) {
        let p = self.pick_in(player, None);
        (p.volume, p.source)
    }

    /// [`Self::pick`] in the player's `state`: the offset added (never to an asked volume), the quiet-hours cap,
    /// then the ceiling.
    pub fn pick_in(&self, player: Option<(i64, bool, bool)>, state: Option<State>) -> Pick {
        let (mut volume, mut source) = (self.base, if self.explicit { "asked" } else { "room" });
        if let Some((level, false, false)) = player.filter(|_| !self.explicit) {
            if level > volume {
                (volume, source) = (level, "player");
            }
        }
        let offset = if self.explicit {
            0
        } else {
            self.offset_in(state)
        };
        volume = volume.saturating_add(offset);
        let quiet_cap = self.quiet_cap.unwrap_or(self.base.saturating_add(offset));
        if self.quiet && volume > quiet_cap {
            (volume, source) = (quiet_cap, "quiet_hours");
        }
        if volume > self.max {
            (volume, source) = (self.max, "ceiling");
        }
        Pick {
            volume: volume.clamp(0, 100),
            source,
            offset,
        }
    }
}

/// The Sonos local API's `playerVolume:1 getVolume` for `player`.
pub fn ask(player: &Value) -> Value {
    obj(vec![
        ("namespace", s("playerVolume:1")),
        ("command", s("getVolume")),
        ("playerId", player.clone()),
    ])
}

/// The player's (volume, muted, fixed) from the `getVolume` answer, None when it failed or is not that shape.
pub fn player_volume(answer: Option<&Value>) -> Option<(i64, bool, bool)> {
    let Value::List(items) = answer? else {
        return None;
    };
    let body = items.get(1)?;
    let volume = match body.get("volume")? {
        Value::Int(n) => n.parse::<i64>().ok()?,
        _ => return None,
    };
    let flag = |key: &str| body.get(key).is_some_and(|v| v.truthy());
    Some((volume, flag("muted"), flag("fixed")))
}

/// The clip volume for a Sonos speak, recorded in `out` (`volume_player`, `volume_source`, `volume_played`; and
/// `volume_state` when the state was read, `volume_offset` when one applied, `max_volume` when the ceiling held it).
#[cfg(test)]
pub fn follow(clip: &ClipVolume, answer: Option<&Value>, out: &mut Value) -> i64 {
    follow_in(clip, answer, None, out)
}

/// [`follow`] in the player's `state`.
pub fn follow_in(
    clip: &ClipVolume,
    answer: Option<&Value>,
    state: Option<State>,
    out: &mut Value,
) -> i64 {
    let player = player_volume(answer);
    let pick = clip.pick_in(player, state);
    if let Some((level, _, _)) = player {
        set(out, "volume_player", Value::int(level));
    }
    if let Some(state) = state {
        set(out, "volume_state", s(state.word()));
    }
    if pick.offset != 0 {
        set(out, "volume_offset", Value::int(pick.offset));
    }
    set(out, "volume_source", s(pick.source));
    set(out, "volume_played", Value::int(pick.volume));
    if pick.source == "ceiling" {
        set(out, "max_volume", Value::int(clip.max));
    }
    pick.volume
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(json: &str) -> Value {
        crate::pyjson::loads(&crate::pyjson::str_of(json)).unwrap()
    }

    fn clip(json: &str, volume: Option<i64>, quiet: bool) -> ClipVolume {
        ClipVolume::from_target(&with_volume(&target(json), volume, quiet))
            .ok()
            .expect("a clip volume")
    }

    #[test]
    fn a_speak_follows_a_louder_player_and_never_a_quieter_one() {
        let room = clip(r#"{"volume": 25}"#, None, false);
        assert_eq!(room.pick(Some((48, false, false))), (48, "player"));
        assert_eq!(room.pick(Some((12, false, false))), (25, "room"));
        assert_eq!(
            room.pick(None),
            (25, "room"),
            "the read failed: the room's volume"
        );
        assert_eq!(
            room.pick(Some((48, true, false))),
            (25, "room"),
            "a muted player"
        );
        assert_eq!(
            room.pick(Some((48, false, true))),
            (25, "room"),
            "a fixed-volume player"
        );
    }

    #[test]
    fn an_asked_volume_is_played_as_asked() {
        let asked = clip(r#"{"volume": 25}"#, Some(40), false);
        assert_eq!(asked.pick(Some((70, false, false))), (40, "asked"));
        assert_eq!(asked.pick(Some((10, false, false))), (40, "asked"));
    }

    #[test]
    fn quiet_hours_cap_the_volume_at_the_room_default_or_its_quiet_volume() {
        let night = clip(r#"{"volume": 25}"#, None, true);
        assert_eq!(night.pick(Some((60, false, false))), (25, "quiet_hours"));
        let asked = clip(r#"{"volume": 25, "quiet_volume": 15}"#, Some(40), true);
        assert_eq!(asked.pick(None), (15, "quiet_hours"));
        let low = clip(r#"{"volume": 25, "quiet_volume": 15}"#, None, true);
        assert_eq!(low.pick(Some((10, false, false))), (15, "quiet_hours"));
    }

    #[test]
    fn the_get_volume_answer_is_read_and_recorded() {
        let answer =
            target(r#"[{"success": true}, {"volume": 42, "muted": false, "fixed": false}]"#);
        assert_eq!(player_volume(Some(&answer)), Some((42, false, false)));
        assert_eq!(
            player_volume(Some(&target(r#"[{"success": false}, {}]"#))),
            None
        );
        assert_eq!(player_volume(None), None);
        let mut out = target("{}");
        assert_eq!(
            follow(
                &clip(r#"{"volume": 25}"#, None, false),
                Some(&answer),
                &mut out
            ),
            42
        );
        assert_eq!(
            crate::pyjson::dumps(&out, None),
            r#"{"volume_player": 42, "volume_source": "player", "volume_played": 42}"#
        );
        assert_eq!(
            py_str_of(&ask(&s("RINCON_1"))),
            r#"{"namespace": "playerVolume:1", "command": "getVolume", "playerId": "RINCON_1"}"#
        );
    }

    /// A followed player or a rooms-file volume over the ceiling is clamped; the default is 50.
    #[test]
    fn a_followed_player_over_the_ceiling_is_clamped_at_max_volume() {
        let room = clip(r#"{"volume": 25}"#, None, false);
        assert_eq!(room.max, MAX_VOLUME);
        assert_eq!(room.pick(Some((80, false, false))), (50, "ceiling"));
        let capped = clip(r#"{"volume": 25, "max_volume": 35}"#, None, false);
        assert_eq!(capped.pick(Some((48, false, false))), (35, "ceiling"));
        assert_eq!(capped.pick(Some((30, false, false))), (30, "player"));
        let loud_row = clip(r#"{"volume": 70, "max_volume": 40}"#, None, false);
        assert_eq!(
            loud_row.pick(None),
            (40, "ceiling"),
            "a rooms-file volume over its own ceiling"
        );
        let mut out = target("{}");
        let answer =
            target(r#"[{"success": true}, {"volume": 80, "muted": false, "fixed": false}]"#);
        assert_eq!(follow(&room, Some(&answer), &mut out), 50);
        assert_eq!(
            py_str_of(&out),
            r#"{"volume_player": 80, "volume_source": "ceiling", "volume_played": 50, "max_volume": 50}"#
        );
    }

    /// An asked volume over the ceiling is refused in the words the brain speaks; at the ceiling it plays.
    #[test]
    fn an_asked_volume_over_the_ceiling_is_refused_with_a_reason() {
        let row = target(r#"{"volume": 25, "max_volume": 50}"#);
        let refused = asked("living-room", &row, Some(80), false).expect_err("over the ceiling");
        assert_eq!(
            py_str_of(&refused),
            r#"{"ok": false, "room": "living-room", "error": "the living room speaker is capped at 50", "reason": "volume_ceiling", "volume_asked": 80, "max_volume": 50}"#
        );
        let at = asked("living-room", &row, Some(50), false).expect("at the ceiling");
        let at = ClipVolume::from_target(&at).ok().expect("a clip volume");
        assert_eq!(at.pick(Some((10, false, false))), (50, "asked"));
        let plain = target(r#"{"volume": 25}"#);
        assert!(
            asked("kitchen", &plain, Some(51), false).is_err(),
            "the default ceiling"
        );
        assert!(asked("kitchen", &plain, None, false).is_ok());
    }

    /// A soundbar's clip is fine over the TV and too quiet idle, so the offset is per state.
    #[test]
    fn the_offset_follows_the_players_state_and_stays_under_the_ceiling() {
        let arc = clip(
            r#"{"volume": 25, "max_volume": 50, "clip_offset_idle": 15, "clip_offset_tv": 0}"#,
            None,
            false,
        );
        assert!(arc.wants_state());
        let idle = arc.pick_in(Some((13, false, false)), Some(State::Idle));
        assert_eq!((idle.volume, idle.source, idle.offset), (40, "room", 15));
        let tv = arc.pick_in(Some((13, false, false)), Some(State::Tv));
        assert_eq!((tv.volume, tv.source, tv.offset), (25, "room", 0));
        let loud = arc.pick_in(Some((45, false, false)), Some(State::Idle));
        assert_eq!((loud.volume, loud.source), (50, "ceiling"));
        let unread = arc.pick_in(None, None);
        assert_eq!(
            (unread.volume, unread.offset),
            (25, 0),
            "no state read: the plain clip_offset (0)"
        );
        let asked = clip(r#"{"volume": 25, "clip_offset_idle": 15}"#, Some(30), false);
        assert_eq!(
            asked.pick_in(None, Some(State::Idle)).volume,
            30,
            "an asked volume plays as asked"
        );
        let night = clip(r#"{"volume": 25, "clip_offset_idle": 15}"#, None, true);
        let night = night.pick_in(Some((60, false, false)), Some(State::Idle));
        assert_eq!(
            (night.volume, night.source),
            (40, "quiet_hours"),
            "the quiet cap carries the offset"
        );
        let mut out = target("{}");
        let answer =
            target(r#"[{"success": true}, {"volume": 13, "muted": false, "fixed": false}]"#);
        assert_eq!(
            follow_in(&arc, Some(&answer), Some(State::Idle), &mut out),
            40
        );
        assert_eq!(
            py_str_of(&out),
            r#"{"volume_player": 13, "volume_state": "idle", "volume_offset": 15, "volume_source": "room", "volume_played": 40}"#
        );
        assert!(!clip(r#"{"volume": 25, "clip_offset": 5}"#, None, false).wants_state());
    }

    #[test]
    fn a_sonos_group_reads_as_tv_music_or_idle() {
        let hdmi = Some("linein.homeTheater.hdmi");
        assert_eq!(
            State::of_sonos(Some("PLAYBACK_STATE_PLAYING"), hdmi),
            State::Tv
        );
        assert_eq!(
            State::of_sonos(Some("PLAYBACK_STATE_IDLE"), hdmi),
            State::Tv
        );
        assert_eq!(
            State::of_sonos(Some("PLAYBACK_STATE_PLAYING"), Some("station")),
            State::Music
        );
        assert_eq!(
            State::of_sonos(Some("PLAYBACK_STATE_PAUSED"), None),
            State::Idle
        );
        assert_eq!(State::of_sonos(None, None), State::Idle);
        assert_eq!(State::from_word("tv"), Some(State::Tv));
        assert_eq!(State::from_word("loud"), None);
    }

    fn py_str_of(v: &Value) -> String {
        crate::pyjson::dumps(v, None)
    }

    #[test]
    fn clamp_volume_clamps_asked_over_ceiling_and_base_volume_still_follows_louder_player() {
        let row = target(r#"{"volume": 25, "max_volume": 40, "clip_offset_idle": 5}"#);
        // Without --clamp-volume, asked 60 is refused; with --clamp-volume it clamps to 40 (source ceiling).
        assert!(resolve("living-room", &row, Some(60), None, false, false).is_err());
        let clamped_target = resolve("living-room", &row, Some(60), None, true, false).unwrap();
        let clamped = ClipVolume::from_target(&clamped_target).ok().unwrap();
        assert_eq!(clamped.pick(Some((10, false, false))), (40, "ceiling"));
        let mut out = target("{}");
        assert_eq!(follow_in(&clamped, None, None, &mut out), 40);
        assert_eq!(out.get("volume_source"), Some(&s("ceiling")));
        assert_eq!(out.get("max_volume"), Some(&Value::int(40)));

        // --base-volume sets the base level without explicit, so a louder active player and offsets still apply.
        let base_target = resolve("living-room", &row, None, Some(30), false, false).unwrap();
        let base = ClipVolume::from_target(&base_target).ok().unwrap();
        assert!(!base.explicit);
        assert_eq!(base.pick(Some((15, false, false))), (30, "room"));
        assert_eq!(base.pick(Some((38, false, false))), (38, "player"));
        assert_eq!(base.pick(Some((55, false, false))), (40, "ceiling"));
        let idle = base.pick_in(Some((15, false, false)), Some(State::Idle));
        assert_eq!((idle.volume, idle.source, idle.offset), (35, "room", 5));
        // --base-volume above max_volume clamps cleanly rather than erroring.
        let high_base = resolve("living-room", &row, None, Some(65), false, false).unwrap();
        assert_eq!(
            ClipVolume::from_target(&high_base).ok().unwrap().pick(None),
            (40, "ceiling")
        );
    }
}
