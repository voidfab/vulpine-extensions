//! A Sonos whose saved address answers nothing is looked for once, by its own name, before the speak
//! fails. The search is the speaker's own SSDP answer (ZonePlayer) and its device description, so an address the
//! router handed to someone else is never taken for the speaker: the description must carry the speaker's room
//! name or its RINCON id. A target that names neither is not searched for (nothing to tell it by).

use crate::net::PyErr;
use crate::pyjson::Value;
use crate::{get, hermetic, named, net, s, set, xml_text, Fail, R};
use std::net::TcpStream;

/// The receipt's reason for a speaker that answered no dial (and the error's name below).
pub const SPEAKER_UNREACHABLE: &str = "speaker_unreachable";
const UNREACHABLE: &str = "SpeakerUnreachable";

/// The dial bound for a Sonos websocket: a dead speaker is told in this, not in the 6 s read bound.
pub const DIAL_S: f64 = 1.5;
/// One SSDP round (the recv granularity is one second).
const SEARCH_S: f64 = 1.0;
const DESCRIBE_S: f64 = 1.0;
const SSDP_ADDR: (&str, u16) = ("239.255.255.250", 1900);
const ZONE_PLAYER: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";

/// A dial that failed, as the speak path names it; `msg` keeps what the socket said.
pub fn unreachable(dial: &PyErr) -> Fail {
    Fail::Py(PyErr::new(UNREACHABLE, dial.named()))
}

/// What a failed play puts in its receipt: a speaker that did not answer the dial says so in one short clause the
/// brain speaks as it is, with the reason the doctor reads; any other failure is named as before.
pub fn set_play_failure(receipt: &mut Value, room: &str, e: &PyErr) {
    set(receipt, "ok", Value::Bool(false));
    if e.name == UNREACHABLE {
        set(receipt, "reason", s(SPEAKER_UNREACHABLE));
        set(
            receipt,
            "error",
            s(&format!("the {room} speaker is not answering")),
        );
        set(receipt, "detail", s(&e.msg));
    } else {
        set(receipt, "error", named(e));
    }
}

/// A dialled socket and where it went.
pub struct Dialled {
    pub raw: TcpStream,
    pub host: String,
    pub port: u16,
}

/// Dial the speaker in the bound; when its saved address answers nothing, look once by name and dial what answers.
/// The error is the first dial's (or the moved speaker's own), as the socket said it.
pub fn connect(target: &Value, host: &str, port: u16) -> Result<Dialled, PyErr> {
    let first = match net::TlsWebSocket::dial(host, port, DIAL_S, 6.0) {
        Ok(raw) => {
            return Ok(Dialled {
                raw,
                host: host.to_string(),
                port,
            })
        }
        Err(first) => first,
    };
    let who = identity(target).map_err(|_unknown| first.clone())?;
    let Some(found) = find(&who) else {
        return Err(first);
    };
    let new_port = hermetic().sonos_ws_port.unwrap_or(port);
    let raw = net::TlsWebSocket::dial(&found, new_port, DIAL_S, 6.0)?;
    Ok(Dialled {
        raw,
        host: found,
        port: new_port,
    })
}

/// What tells this speaker from the others: its RINCON id (the websocket player id without its `_01400` suffix,
/// or a `udn` / `rincon` key) and its room name (a `sonos_name` key, else the `Sonos/HA name: X` of its label).
#[derive(Debug, Default, PartialEq)]
pub struct Identity {
    pub rincon: Option<String>,
    pub room_name: Option<String>,
}

fn text_of(target: &Value, key: &str) -> R<Option<String>> {
    Ok(match get(target, key)? {
        Some(Value::Str(_)) => get(target, key)?.map(|v| crate::py_str(&v)),
        _ => None,
    }
    .filter(|v| !v.trim().is_empty()))
}

pub fn identity(target: &Value) -> R<Identity> {
    let mut rincon = text_of(target, "udn")?.or(text_of(target, "rincon")?);
    if rincon.is_none() {
        rincon = text_of(target, "player_id")?;
    }
    let rincon = rincon.map(|r| {
        let r = r.strip_prefix("uuid:").unwrap_or(&r);
        r.split("_0").next().unwrap_or(r).to_string()
    });
    let mut room_name = text_of(target, "sonos_name")?;
    if room_name.is_none() {
        if let Some(label) = text_of(target, "label")? {
            room_name = label
                .split_once("name: ")
                .map(|(_, rest)| rest.trim_end_matches(')').trim().to_string())
                .filter(|n| !n.is_empty());
        }
    }
    Ok(Identity { rincon, room_name })
}

/// The `LOCATION:` host and the header's own text.
fn location_of(packet: &str) -> Option<String> {
    packet.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim().to_string())
    })
}

fn host_of(location: &str) -> Option<String> {
    let rest = location.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    (!host.is_empty()).then(|| host.to_string())
}

/// Does this device description describe the speaker we look for.
pub fn describes(doc: &str, who: &Identity) -> bool {
    if let (Some(want), Some(udn)) = (&who.rincon, xml_text(doc, "UDN")) {
        if udn
            .trim()
            .trim_start_matches("uuid:")
            .starts_with(want.as_str())
        {
            return true;
        }
    }
    if let (Some(want), Some(name)) = (&who.room_name, xml_text(doc, "roomName")) {
        return name.trim().eq_ignore_ascii_case(want);
    }
    false
}

/// Look once for the speaker; the host it answers from now, or `None`. Never an error: a search that fails is a
/// speaker not found.
pub fn find(who: &Identity) -> Option<String> {
    if who.rincon.is_none() && who.room_name.is_none() {
        return None;
    }
    let message = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {}:{}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {ZONE_PLAYER}\r\n\r\n",
        SSDP_ADDR.0, SSDP_ADDR.1
    );
    let (host, port) = match &hermetic().ssdp_target {
        Some(t) => {
            let (h, p) = t.rsplit_once(':')?;
            (h.to_string(), p.parse::<u16>().ok()?)
        }
        None => (SSDP_ADDR.0.to_string(), SSDP_ADDR.1),
    };
    let answers = net::ssdp_round(message.as_bytes(), (&host, port), SEARCH_S).ok()?;
    let mut tried: Vec<String> = Vec::new();
    for (_from, data) in answers {
        let text = String::from_utf8_lossy(&data).into_owned();
        let Some(location) = location_of(&text) else {
            continue;
        };
        if tried.contains(&location) {
            continue;
        }
        tried.push(location.clone());
        let Ok((_, raw)) = net::urlopen(&location, "GET", &[], None, DESCRIBE_S) else {
            continue;
        };
        if describes(&String::from_utf8_lossy(&raw), who) {
            return host_of(&location);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{obj, s};

    #[test]
    fn the_label_of_the_saved_kitchen_names_its_sonos_room() {
        let target = obj(vec![(
            "label",
            s("Kitchen — Sonos (Sonos/HA name: Dining Room)"),
        )]);
        let who = identity(&target).ok().unwrap();
        assert_eq!(who.room_name.as_deref(), Some("Dining Room"));
        assert_eq!(who.rincon, None);
    }

    #[test]
    fn a_player_id_is_a_rincon_without_its_port_suffix() {
        let target = obj(vec![("player_id", s("RINCON_ABC123_01400"))]);
        assert_eq!(
            identity(&target).ok().unwrap().rincon.as_deref(),
            Some("RINCON_ABC123")
        );
    }

    #[test]
    fn a_description_of_another_speaker_is_not_ours() {
        let who = Identity {
            rincon: None,
            room_name: Some("Dining Room".into()),
        };
        assert!(describes("<roomName>Dining Room</roomName>", &who));
        assert!(!describes("<roomName>Kitchen</roomName>", &who));
        assert!(!describes("<device></device>", &who));
    }

    #[test]
    fn an_unnamed_target_is_never_searched_for() {
        assert_eq!(find(&Identity::default()), None);
    }
}
