//! Opt-in announcements from fresh, non-retained Ring motion snapshots.

use super::*;

pub(super) struct RingAnnouncements {
    enabled: bool,
    cameras: Vec<(String, Value)>,
    last: std::collections::HashMap<String, i64>,
}

impl RingAnnouncements {
    pub(super) fn new(block: &Value) -> Result<Self, PyErr> {
        let mut cameras = Vec::new();
        for (_, spec) in py::items(&or_dict(get(block, "cameras")?))? {
            let subject = py::text_or_empty(get(&spec, "subject")?);
            if is_ring_subject(&subject) {
                cameras.push((subject, spec));
            }
        }
        Ok(Self {
            enabled: get(block, "announce_events")?.is_some_and(Value::truthy),
            cameras,
            last: std::collections::HashMap::new(),
        })
    }

    pub(super) fn event(
        &mut self,
        record: &Value,
        retained: bool,
        now: f64,
    ) -> Result<Option<Value>, PyErr> {
        if !self.enabled || retained || get(record, "event")? != Some(&s("motion")) {
            return Ok(None);
        }
        let subject = py::text_or_empty(get(record, "subject")?);
        let Some(stamp @ (Value::Int(_) | Value::Float(_))) = get(record, "timestamp")? else {
            return Ok(None);
        };
        let stamp = py::as_f64(stamp);
        if !stamp.is_finite() || stamp > now + 5.0 || now - stamp > 60.0 {
            return Ok(None);
        }
        let Some((_, spec)) = self.cameras.iter().find(|(name, _)| *name == subject) else {
            return Ok(None);
        };
        if !get(spec, "announce")?.is_some_and(Value::truthy) {
            return Ok(None);
        }
        let stamp = stamp as i64;
        if self.last.get(&subject).is_some_and(|last| *last >= stamp) {
            return Ok(None);
        }
        self.last.insert(subject.clone(), stamp);
        let event_subject = get(spec, "event_subject")?
            .filter(|v| v.truthy())
            .map(text)
            .unwrap_or_else(|| format!("{subject}/motion"));
        let mut row = dict(vec![
            ("type", s("event")),
            ("kind", s("camera")),
            ("source", s("ring")),
            ("subject", s(&event_subject)),
            ("state", s("motion")),
            ("camera", s(&subject)),
            ("label", s("motion")),
            ("phase", s("new")),
        ]);
        for key in ["room", "place"] {
            if let Some(value) = get(spec, key)?.filter(|v| v.truthy()) {
                set(&mut row, key, value.clone());
            }
        }
        Ok(Some(row))
    }
}
