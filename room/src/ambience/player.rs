//! The players an ambience plays on: Home Assistant's `media_player` services and direct UPnP
//! AVTransport, the same driver structs `speak` and `play` use, driven for a long stream instead of a clip. A
//! `sonos_clip` room plays ambience through the same Sonos over UPnP (port 1400, or the row's `upnp_port`): an
//! audio clip is an overlay for a sentence, not forty minutes of rain. An Echo (`alexa`) and a `cli` row cannot play
//! a stream.
//!
//! Before anything plays, the player's volume is read and set to the ambience volume; at the end the player is
//! stopped and its volume put back, but only while it is still on this stream: if someone has put music on since,
//! it is left alone (`handed_over`).
//!
//! Each call that starts or ends the play is one named hop: an HTTP 500 is tried once more after
//! [`RETRY_PAUSE`], and an error that stands says which hop answered it.

use crate::pyjson::{lossy, Value};
use crate::{get, index, obj, py_str, s, set, xml_escape, xml_text, Fail, Ha, Upnp, R};

/// How long after an HTTP 500 the same call is tried once more: a speaker between two streams answers 500 for a
/// moment. Nothing waits when no call fails.
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(300);

/// One call to the player, named: tried once more on an HTTP 500, and an HTTP error that stands names `hop` and the
/// renderer's own UPnP error code when its answer carries one. Every call made through here can be repeated: it sets
/// a value, or starts or stops the same stream.
fn hop<T>(hop: &str, mut call: impl FnMut() -> R<T>) -> R<T> {
    let first = call();
    let answered_500 =
        matches!(&first, Err(Fail::Py(e)) if e.http.as_ref().is_some_and(|(code, _)| *code == 500));
    let result = if answered_500 {
        std::thread::sleep(RETRY_PAUSE);
        call()
    } else {
        first
    };
    result.map_err(|fail| match fail {
        Fail::Py(mut e) => {
            let code = e
                .http
                .as_ref()
                .and_then(|(_, body)| xml_text(&String::from_utf8_lossy(body), "errorCode"))
                .filter(|c| (1..=5).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_digit()));
            let again = if answered_500 { ", tried twice" } else { "" };
            let upnp = code.map_or(String::new(), |c| format!(", UPnP error {c}"));
            e.msg = format!("{} (from {hop}{upnp}{again})", e.msg);
            Fail::Py(e)
        }
        other => other,
    })
}

/// What the player was like before the ambience began.
#[derive(Debug, Clone, PartialEq)]
pub struct Before {
    /// Home Assistant's `volume_level` (0..1) or the renderer's volume (0..100), as read.
    pub volume: Option<Value>,
}

pub enum Player {
    Ha(Ha),
    Upnp(Upnp),
}

/// The target the ambience drives for a room row: the row itself for `ha` and `upnp`, the Sonos's own UPnP for a
/// `sonos_clip` row, or the row's `ambience` object when it names one. `Err` is the refusal, as words.
pub fn ambience_target(target: &Value) -> Result<Value, String> {
    if let Some(over) = target
        .get("ambience")
        .filter(|v| matches!(v, Value::Dict(_)))
    {
        return Ok(over.clone());
    }
    let driver = target
        .get("driver")
        .map_or_else(|| "ha".to_string(), py_str);
    match driver.as_str() {
        "ha" | "upnp" => Ok(target.clone()),
        "sonos_clip" => {
            let Some(host) = target.get("host").cloned() else {
                return Err("this Sonos row has no host".to_string());
            };
            let mut upnp = obj(vec![("driver", s("upnp")), ("host", host)]);
            if let Some(port) = target.get("upnp_port") {
                set(&mut upnp, "port", port.clone());
            }
            for key in [
                "volume",
                "label",
                "wav_rate",
                "ambience_volume",
                "ambience_minutes",
                "ambience_fade_s",
                "ambience_preset",
                "ambience_lead_s",
            ] {
                if let Some(v) = target.get(key) {
                    set(&mut upnp, key, v.clone());
                }
            }
            Ok(upnp)
        }
        "alexa" => Err("an Echo speaks text only; it cannot play ambience".to_string()),
        "cli" => Err("a command-line row cannot play a long stream".to_string()),
        other => Err(format!("driver {other} cannot play ambience")),
    }
}

impl Player {
    pub fn from_target(target: &Value) -> R<Self> {
        let driver = get(target, "driver")?.map_or_else(|| "ha".to_string(), |d| py_str(&d));
        match driver.as_str() {
            "upnp" => Ok(Player::Upnp(Upnp::new(target)?)),
            _ => Ok(Player::Ha(Ha::new(target)?)),
        }
    }

    /// Read the volume, set the ambience volume, and point the player at `url`.
    pub fn begin(&mut self, url: &str, volume: i64, title: &str) -> R<Before> {
        match self {
            Player::Ha(ha) => {
                let pre = hop("Home Assistant, reading the player", || ha.state())?;
                let before = Before {
                    volume: pre
                        .get("volume_level")
                        .filter(|v| !matches!(v, Value::Null))
                        .cloned(),
                };
                hop("Home Assistant, volume_set", || {
                    ha_volume(ha, &level(volume))
                })?;
                hop("Home Assistant, play_media", || ha_play(ha, url))?;
                Ok(before)
            }
            Player::Upnp(upnp) => {
                hop("the speaker, its description", || upnp.controls().map(drop))?;
                let state = hop("the speaker, GetTransportInfo", || upnp.transport_state())?;
                if state.as_deref() == Some("PLAYING") {
                    hop("the speaker, Stop", || upnp.avt("Stop", &[]))?;
                }
                let pre = hop("the speaker, GetVolume", || upnp.volume())?;
                if pre.is_some() {
                    hop("the speaker, SetVolume", || {
                        upnp.rc(
                            "SetVolume",
                            &[("DesiredVolume", volume.clamp(0, 100).to_string())],
                        )
                    })?;
                }
                let meta = xml_escape(&format!(
                    "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\"><item id=\"vulpine-ambience\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title><upnp:class>object.item.audioItem.musicTrack</upnp:class><res protocolInfo=\"http-get:*:audio/wav:*\">{}</res></item></DIDL-Lite>",
                    xml_escape(title),
                    xml_escape(url)
                ));
                hop("the speaker, SetAVTransportURI", || {
                    upnp.avt(
                        "SetAVTransportURI",
                        &[
                            ("CurrentURI", xml_escape(url)),
                            ("CurrentURIMetaData", meta.clone()),
                        ],
                    )
                })?;
                hop("the speaker, Play", || {
                    upnp.avt("Play", &[("Speed", "1".to_string())])
                })?;
                Ok(Before {
                    volume: pre.map(Value::int),
                })
            }
        }
    }

    /// Is the player still on `url`: `Some(false)` when it is on something else, `None` when it cannot say.
    pub fn ours(&mut self, url: &str) -> R<Option<bool>> {
        match self {
            Player::Ha(ha) => {
                let state = ha.state()?;
                Ok(match state.get("media_content_id") {
                    Some(Value::Str(id)) => Some(lossy(id) == url),
                    _ => None,
                })
            }
            Player::Upnp(upnp) => {
                let info = upnp.avt("GetMediaInfo", &[])?;
                Ok(xml_text(&info, "CurrentURI").map(|uri| unescape(&uri) == url))
            }
        }
    }

    /// Set the volume to `volume` (0..100).
    pub fn set_volume(&mut self, volume: i64) -> R<()> {
        match self {
            Player::Ha(ha) => ha_volume(ha, &level(volume)),
            Player::Upnp(upnp) => upnp
                .rc(
                    "SetVolume",
                    &[("DesiredVolume", volume.clamp(0, 100).to_string())],
                )
                .map(drop),
        }
    }

    pub fn stop(&mut self) -> R<()> {
        match self {
            Player::Ha(ha) => hop("Home Assistant, media_stop", || {
                ha.request(
                    "POST",
                    "/api/services/media_player/media_stop",
                    Some(&obj(vec![("entity_id", ha.entity.clone())])),
                    15.0,
                )
                .map(drop)
            }),
            Player::Upnp(upnp) => hop("the speaker, Stop", || upnp.avt("Stop", &[]).map(drop)),
        }
    }

    /// Put the volume back as `before` read it.
    pub fn restore(&mut self, before: &Before) -> R<()> {
        let Some(volume) = before.volume.clone() else {
            return Ok(());
        };
        match self {
            Player::Ha(ha) => hop("Home Assistant, volume_set", || ha_volume(ha, &volume)),
            Player::Upnp(upnp) => hop("the speaker, SetVolume", || {
                upnp.rc("SetVolume", &[("DesiredVolume", py_str(&volume))])
                    .map(drop)
            }),
        }
    }
}

/// 0..100 as Home Assistant's 0..1 level.
fn level(volume: i64) -> Value {
    Value::Float(f64::from(i32::try_from(volume.clamp(0, 100)).unwrap_or(0)) / 100.0)
}

fn ha_volume(ha: &Ha, level: &Value) -> R<()> {
    ha.request(
        "POST",
        "/api/services/media_player/volume_set",
        Some(&obj(vec![
            ("entity_id", ha.entity.clone()),
            ("volume_level", level.clone()),
        ])),
        15.0,
    )
    .map(drop)
}

/// `play_media` with the stream; the `media` shape when this Home Assistant wants it (as `speak` does).
fn ha_play(ha: &Ha, url: &str) -> R<()> {
    let media = obj(vec![
        ("media_content_id", s(url)),
        ("media_content_type", s("music")),
    ]);
    let mut body = obj(vec![("entity_id", ha.entity.clone())]);
    for key in ["media_content_id", "media_content_type"] {
        set(&mut body, key, index(&media, key)?);
    }
    match ha.request(
        "POST",
        "/api/services/media_player/play_media",
        Some(&body),
        15.0,
    ) {
        Ok(_) => Ok(()),
        Err(Fail::Py(e))
            if e.name == "HTTPError"
                && e.http.as_ref().is_some_and(|(code, raw)| {
                    *code == 400 && String::from_utf8_lossy(raw).contains("media_content")
                }) =>
        {
            let nested = obj(vec![("entity_id", ha.entity.clone()), ("media", media)]);
            ha.request(
                "POST",
                "/api/services/media_player/play_media",
                Some(&nested),
                15.0,
            )
            .map(drop)
        }
        Err(other) => Err(other),
    }
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}
