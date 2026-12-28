//! Resolve a camera to a configured go2rtc key without opening a feed.

use vulpine_home::py;
use vulpine_home::pyjson::{lossy, Value};

use crate::hops::Frigate;
use crate::Py;

fn text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::Str(chars) => Some(lossy(chars)),
        _ => None,
    }
}

pub(crate) fn lookup(row: &Value, home: &Value, frigate: &mut Frigate) -> Py<Vec<String>> {
    frigate.login()?;
    let endpoint = format!("{}/api/go2rtc/streams", frigate.url);
    const LIMIT: usize = 2 * 1024 * 1024;
    let bytes = frigate.open(&endpoint, None, LIMIT + 1)?;
    if bytes.len() > LIMIT {
        return Ok(Vec::new());
    }
    Ok(keys(row, home, &py::loads_bytes(&bytes)?))
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 80
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn keys(row: &Value, home: &Value, streams: &Value) -> Vec<String> {
    if text(row, "source").as_deref() == Some("frigate") {
        return text(row, "camera")
            .filter(|key| valid_key(key))
            .filter(|key| matches!(streams.get(key).and_then(|stream| stream.get("producers")), Some(Value::List(rows)) if !rows.is_empty()))
            .into_iter()
            .collect();
    }
    let Some(Value::Dict(cameras)) = home.get("ring").and_then(|ring| ring.get("cameras")) else {
        return Vec::new();
    };
    let subject = row.get("subject");
    let mut devices = cameras
        .iter()
        .filter(|(_, spec)| spec.get("subject") == subject);
    let Some((device, _)) = devices.next() else {
        return Vec::new();
    };
    let device = lossy(device);
    if devices.next().is_some()
        || device.len() != 12
        || !device.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Vec::new();
    }
    let expected = format!("{device}_live");
    let Value::Dict(streams) = streams else {
        return Vec::new();
    };
    streams
        .iter()
        .filter_map(|(key, stream)| {
            let key = lossy(key);
            if !key.starts_with("ring_") || !valid_key(&key) {
                return None;
            }
            let Value::List(producers) = stream.get("producers")? else {
                return None;
            };
            let [producer] = producers.as_slice() else {
                return None;
            };
            let url = text(producer, "url")?;
            let (authority, path) = url.strip_prefix("rtsp://")?.split_once('/')?;
            let host = authority.strip_suffix(":8654")?;
            (!host.is_empty() && !host.contains(['?', '#']) && path.eq_ignore_ascii_case(&expected))
                .then_some(key)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_key_requires_one_exact_live_producer() {
        let row = py::loads_bytes(br#"{"source":"ring","subject":"entry"}"#).unwrap();
        let home = py::loads_bytes(br#"{"ring":{"cameras":{"012345abcdef":{"subject":"entry"}}}}"#)
            .unwrap();
        let streams = py::loads_bytes(br#"{
            "ring_entry":{"producers":[{"url":"rtsp://fixture:8654/012345abcdef_live"}]},
            "ring_other":{"producers":[{"url":"rtsp://fixture:8654/prefix_012345abcdef_live"}]},
            "ring_wrong_port":{"producers":[{"url":"rtsp://fixture:8554/012345abcdef_live"}]},
            "ring_mixed":{"producers":[{"url":"rtsp://fixture:8654/012345abcdef_live"},{"url":"rtsp://fixture:8654/other"}]}
        }"#).unwrap();
        assert_eq!(keys(&row, &home, &streams), ["ring_entry"]);
    }
}
