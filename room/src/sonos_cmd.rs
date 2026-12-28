//! Sonos local websocket `cmdId` correlation.
//!
//! Every non-empty command carries a unique `cmdId` (`c1`, `c2`, ...); replies are matched
//! by `cmdId`, buffering out-of-order pipelined answers and skipping late/unrelated frames
//! (such as a `getVolume` reply that arrived after its 2 s wait) instead of mistaking them
//! for the next command's reply. Legacy/empty `{}` replies without a `cmdId` still match
//! in arrival order.

use crate::pyjson::{lossy, Value};
use crate::{byte_range, err, get, json_loads_text, net, py_contains, py_str, s, set, R};

pub struct SonosInbox {
    next_cmd_id: u64,
    events: Vec<Value>,
    replies: Vec<(Option<String>, Value)>,
}

impl SonosInbox {
    pub fn new() -> Self {
        Self {
            next_cmd_id: 0,
            events: Vec::new(),
            replies: Vec::new(),
        }
    }

    pub fn take_event(&mut self) -> Option<Value> {
        (!self.events.is_empty()).then(|| self.events.remove(0))
    }

    /// Attach a fresh `cmdId` to any non-empty command dict (empty `{}` stays empty for householdId discovery).
    pub fn stamp_command(&mut self, command: &Value) -> (Value, Option<String>) {
        match command {
            Value::Dict(items) if items.is_empty() => (command.clone(), None),
            Value::Dict(_) => {
                if let Some(Value::Str(existing)) = command.get("cmdId") {
                    return (command.clone(), Some(lossy(existing)));
                }
                self.next_cmd_id = self.next_cmd_id.saturating_add(1);
                let id = format!("c{}", self.next_cmd_id);
                let mut stamped = command.clone();
                set(&mut stamped, "cmdId", s(&id));
                (stamped, Some(id))
            }
            _ => (command.clone(), None),
        }
    }

    /// Send one command without waiting, returning the `cmdId` stamped onto it.
    pub fn send(
        &mut self,
        ws: &mut net::TlsWebSocket,
        command: &Value,
        options: Option<Value>,
    ) -> R<Option<String>> {
        let (stamped, cmd_id) = self.stamp_command(command);
        let opts = options
            .filter(|o| o.truthy())
            .unwrap_or(Value::Dict(Vec::new()));
        ws.send_text(&crate::pyjson::dumps(
            &Value::List(vec![stamped, opts]),
            None,
        ))?;
        Ok(cmd_id)
    }

    /// Classify one parsed Sonos frame into `events` or `replies` (preserving its `cmdId` if present).
    pub fn ingest(&mut self, msg: Value) -> R<()> {
        let head = match &msg {
            Value::List(items) if !items.is_empty() => items[0].clone(),
            _ => Value::Dict(Vec::new()),
        };
        if py_contains(&head, &s("type"))? && !py_contains(&head, &s("success"))? {
            if self.events.len() < byte_range::MAX_SONOS_EVENTS {
                self.events.push(msg);
            }
            return Ok(());
        }
        let cmd_id = match head.get("cmdId") {
            Some(Value::Str(id)) => Some(lossy(id)),
            _ => None,
        };
        if self.replies.len() >= byte_range::MAX_SONOS_EVENTS {
            self.replies.remove(0);
        }
        self.replies.push((cmd_id, msg));
        Ok(())
    }

    /// Pop a buffered reply matching `want_cmd_id` (exact match first, else an untagged reply).
    pub fn take_reply(&mut self, want_cmd_id: Option<&str>) -> Option<Value> {
        if let Some(want) = want_cmd_id {
            if let Some(pos) = self
                .replies
                .iter()
                .position(|(id, _)| id.as_deref() == Some(want))
            {
                return Some(self.replies.remove(pos).1);
            }
        }
        if let Some(pos) = self.replies.iter().position(|(id, _)| id.is_none()) {
            return Some(self.replies.remove(pos).1);
        }
        None
    }

    /// Wait for the reply matching `want_cmd_id`, buffering events and unrelated/out-of-order replies.
    pub fn reply(
        &mut self,
        ws: &mut net::TlsWebSocket,
        command: &Value,
        want_cmd_id: Option<&str>,
        timeout: f64,
    ) -> R<Value> {
        if let Some(matched) = self.take_reply(want_cmd_id) {
            return Ok(matched);
        }
        let deadline =
            std::time::Instant::now() + byte_range::safe_duration(timeout).unwrap_or_default();
        while std::time::Instant::now() < deadline {
            let left = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs_f64();
            let Some(text) = ws.recv_text(left.max(0.1))? else {
                return err("ConnectionError", "sonos websocket closed");
            };
            let msg = json_loads_text(&text)?;
            self.ingest(msg)?;
            if let Some(matched) = self.take_reply(want_cmd_id) {
                return Ok(matched);
            }
        }
        let name = match get(command, "command")? {
            Some(v) => py_str(&v),
            None => "empty".to_string(),
        };
        err("TimeoutError", format!("sonos: no response to {name}"))
    }

    pub fn command(
        &mut self,
        ws: &mut net::TlsWebSocket,
        command: Value,
        options: Option<Value>,
        timeout: f64,
    ) -> R<Value> {
        let cmd_id = self.send(ws, &command, options)?;
        self.reply(ws, &command, cmd_id.as_deref(), timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pyjson::{loads, str_of};

    fn json(text: &str) -> Value {
        loads(&str_of(text)).unwrap()
    }

    #[test]
    fn empty_command_has_no_cmd_id_and_commands_match_out_of_order_and_skip_stale() {
        let mut inbox = SonosInbox::new();
        let (empty, id0) = inbox.stamp_command(&json("{}"));
        assert_eq!(id0, None);
        assert_eq!(crate::pyjson::dumps(&empty, None), "{}");

        let (g, id1) = inbox.stamp_command(&json(r#"{"command": "getVolume"}"#));
        let (m, id2) = inbox.stamp_command(&json(r#"{"command": "getMetadataStatus"}"#));
        let (_, id3) = inbox.stamp_command(&json(r#"{"command": "loadAudioClip"}"#));
        assert_eq!(id1.as_deref(), Some("c1"));
        assert_eq!(id2.as_deref(), Some("c2"));
        assert_eq!(id3.as_deref(), Some("c3"));
        assert_eq!(g.get("cmdId"), Some(&s("c1")));
        assert_eq!(m.get("cmdId"), Some(&s("c2")));

        // Event frame goes to events, never replies; out-of-order c2 arrives before c1.
        inbox
            .ingest(json(r#"[{"type": "audioClipStatus"}, {"audioClips": []}]"#))
            .ok()
            .unwrap();
        inbox
            .ingest(json(
                r#"[{"success": true, "cmdId": "c2"}, {"container": {"type": "tv"}}]"#,
            ))
            .ok()
            .unwrap();
        inbox
            .ingest(json(
                r#"[{"success": true, "cmdId": "c1"}, {"volume": 42}]"#,
            ))
            .ok()
            .unwrap();
        assert!(inbox.take_event().is_some());
        // c3 does not match c1 or c2.
        assert_eq!(inbox.take_reply(Some("c3")), None);
        // c1 gets volume 42, c2 gets metadata container.
        let r1 = inbox.take_reply(Some("c1")).expect("c1 reply");
        assert_eq!(r1.get("0"), None);
        let Value::List(ref items1) = r1 else {
            panic!("list")
        };
        assert_eq!(items1[1].get("volume"), Some(&Value::int(42)));
        let r2 = inbox.take_reply(Some("c2")).expect("c2 reply");
        let Value::List(ref items2) = r2 else {
            panic!("list")
        };
        assert!(items2[1].get("container").is_some());

        // Stale late reply c1 does not hijack c3.
        inbox
            .ingest(json(
                r#"[{"success": true, "cmdId": "c1"}, {"volume": 99}]"#,
            ))
            .ok()
            .unwrap();
        inbox
            .ingest(json(
                r#"[{"success": true, "cmdId": "c3"}, {"id": "CLIP9"}]"#,
            ))
            .ok()
            .unwrap();
        let r3 = inbox.take_reply(Some("c3")).expect("c3 reply");
        let Value::List(ref items3) = r3 else {
            panic!("list")
        };
        assert_eq!(items3[1].get("id"), Some(&s("CLIP9")));
    }
}
