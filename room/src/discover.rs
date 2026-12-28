//! `roomctl discover`: the SSDP renderer sweep and the Alexa-media candidate list (split out of main.rs; no behavior change).

use crate::argparse::Args;
use crate::pyjson::{repr, str_of, Value};
use crate::{
    as_str, err, get, get_or, hashable, hermetic, index, load_rooms, lower, named, net, no_attr,
    obj, py_eq, py_int_of, py_iter, py_strip, room_refusal, s, set, splitlines, xml_text, Fail, Ha,
    Out, R,
};

const SSDP_ADDR: (&str, u16) = ("239.255.255.250", 1900);
const SSDP_SEARCH_TYPES: [&str; 3] = [
    "urn:schemas-upnp-org:service:RenderingControl:1",
    "urn:av-openhome-org:service:Product:1",
    "urn:schemas-upnp-org:device:MediaRenderer:1",
];
const DISCOVER_REQUIRED_SERVICES: [&str; 2] = ["AVTransport", "RenderingControl"];

/// `ssdp_search(mx, timeout)`: {ip: LOCATION} (first answer per ip), in
/// arrival order.
fn ssdp_search(mx: i64, timeout: f64) -> R<Vec<(String, String)>> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for search_type in SSDP_SEARCH_TYPES {
        let message = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {}:{}\r\nMAN: \"ssdp:discover\"\r\nMX: {mx}\r\nST: {search_type}\r\n\r\n",
            SSDP_ADDR.0, SSDP_ADDR.1
        );
        let (host, port) = match &hermetic().ssdp_target {
            Some(t) => {
                let (h, p) = t.rsplit_once(':').unwrap_or(("", t));
                let port = py_int_of(&s(p))?;
                (h.to_string(), u16::try_from(port).unwrap_or(0))
            }
            None => (SSDP_ADDR.0.to_string(), SSDP_ADDR.1),
        };
        for (ip, data) in net::ssdp_round(message.as_bytes(), (&host, port), timeout)? {
            let text = String::from_utf8_lossy(&data).into_owned();
            for line in splitlines(&text) {
                if lower(&line).starts_with("location:") {
                    let location = py_strip(line.split_once(':').map_or("", |(_, r)| r));
                    if !seen.iter().any(|(k, _)| *k == ip) {
                        seen.push((ip.clone(), location));
                    }
                }
            }
        }
    }
    Ok(seen)
}

/// `describe_renderer(location, timeout)`.
fn describe_renderer(location: &str, timeout: f64) -> R<Value> {
    let mut out = obj(vec![("location", s(location))]);
    let doc = match net::urlopen(location, "GET", &[], None, timeout) {
        Ok((_, raw)) => String::from_utf8_lossy(&raw).into_owned(),
        Err(e) => {
            set(&mut out, "renderer", Value::Bool(false));
            set(&mut out, "reason", named(&e));
            return Ok(out);
        }
    };
    for tag in ["friendlyName", "manufacturer", "modelName", "deviceType"] {
        if let Some(value) = xml_text(&doc, tag).filter(|v| !v.is_empty()) {
            set(&mut out, tag, s(&py_strip(&value)));
        }
    }
    let mut services: Vec<String> = Vec::new();
    for chunk in doc.split("<serviceType>").skip(1) {
        if !chunk.contains("</serviceType>") {
            continue;
        }
        let first = chunk.split("</serviceType>").next().unwrap_or("");
        let parts: Vec<&str> = rsplit_n(first, ':', 2);
        if parts.len() < 2 {
            return err("IndexError", "list index out of range");
        }
        let name = parts[parts.len() - 2].to_string();
        if !services.contains(&name) {
            services.push(name);
        }
    }
    services.sort_by_key(|a| str_of(a));
    set(
        &mut out,
        "services",
        Value::List(services.iter().map(|x| s(x)).collect()),
    );
    if !DISCOVER_REQUIRED_SERVICES
        .iter()
        .any(|svc| services.iter().any(|x| x == svc))
    {
        let device = out.get("deviceType").cloned().unwrap_or(Value::Null);
        set(&mut out, "renderer", Value::Bool(false));
        set(
            &mut out,
            "reason",
            s(&format!(
                "publishes no {} (deviceType {})",
                DISCOVER_REQUIRED_SERVICES.join(" or "),
                repr(&device)
            )),
        );
    } else {
        set(&mut out, "renderer", Value::Bool(true));
    }
    Ok(out)
}

/// `text.rsplit(sep, maxsplit)` in left-to-right order.
pub(crate) fn rsplit_n(text: &str, sep: char, maxsplit: usize) -> Vec<&str> {
    let mut parts: Vec<&str> = text.rsplitn(maxsplit + 1, sep).collect();
    parts.reverse();
    parts
}

pub fn cmd_discover(args: &Args, out: &mut Out) -> R<i32> {
    let rooms = load_rooms()?;
    if args.alexa {
        return discover_alexa(&rooms, out);
    }
    let targets = index(&rooms, "targets")?;
    let Value::Dict(items) = &targets else {
        return Err(no_attr(&targets, "items"));
    };
    let mut configured: Vec<(Value, Vec<u32>)> = Vec::new();
    for (name, target) in items {
        if get(target, "host")?.is_some_and(|h| h.truthy()) {
            let host = index(target, "host")?;
            hashable(&host)?;
            match configured.iter_mut().find(|(h, _)| py_eq(h, &host)) {
                Some(slot) => slot.1 = name.clone(),
                None => configured.push((host, name.clone())),
            }
        }
    }
    let mut responders = ssdp_search(2, args.timeout)?;
    responders.sort_by(|a, b| str_of(&a.0).cmp(&str_of(&b.0)));
    let (mut known, mut candidates, mut rejected) = (Vec::new(), Vec::new(), Vec::new());
    for (ip, location) in &responders {
        let mut info = describe_renderer(location, args.fetch_timeout)?;
        set(&mut info, "host", s(ip));
        let room = configured
            .iter()
            .find(|(h, _)| py_eq(h, &s(ip)))
            .map(|(_, n)| n.clone());
        if !info.get("renderer").is_some_and(|r| r.truthy()) {
            rejected.push(info);
        } else if let Some(room) = room {
            set(&mut info, "room", Value::Str(room));
            known.push(info);
        } else {
            candidates.push(info);
        }
    }
    let mut missing: Vec<(Value, Vec<u32>)> = configured
        .iter()
        .filter(|(h, _)| !responders.iter().any(|(ip, _)| py_eq(h, &s(ip))))
        .cloned()
        .collect();
    missing.sort_by(|a, b| match (&a.0, &b.0) {
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    });
    let code = if missing.is_empty() { 0 } else { 4 };
    Ok(out.emit(
        &obj(vec![
            ("ok", Value::Bool(true)),
            ("responders", Value::int(responders.len() as i64)),
            ("known", Value::List(known)),
            ("candidates", Value::List(candidates)),
            ("rejected", Value::List(rejected)),
            (
                "configured_not_seen",
                Value::List(
                    missing
                        .into_iter()
                        .map(|(h, n)| obj(vec![("host", h), ("room", Value::Str(n))]))
                        .collect(),
                ),
            ),
        ]),
        code,
    ))
}

/// `alexa_candidates(services, states, configured)`.
pub(crate) fn alexa_candidates(
    services: &Value,
    states: &Value,
    configured: &[(Value, Vec<u32>)],
) -> R<Vec<Value>> {
    let mut names: Vec<Value> = Vec::new();
    for domain in py_iter(services)? {
        if py_eq(
            &get(&domain, "domain")?.unwrap_or(Value::Null),
            &s("notify"),
        ) {
            let svc = get_or(&domain, "services", Value::Dict(Vec::new()))?;
            let mut list = py_iter(&svc)?;
            list.sort_by(|a, b| match (a, b) {
                (Value::Str(x), Value::Str(y)) => x.cmp(y),
                _ => std::cmp::Ordering::Equal,
            });
            names = list;
        }
    }
    let mut friendly: Vec<(Value, Value)> = Vec::new();
    for st in py_iter(states)? {
        let key = get(&st, "entity_id")?.unwrap_or(Value::Null);
        hashable(&key)?;
        let attrs = match get(&st, "attributes")? {
            Some(a) if a.truthy() => a,
            _ => Value::Dict(Vec::new()),
        };
        let name = get(&attrs, "friendly_name")?.unwrap_or(Value::Null);
        match friendly.iter_mut().find(|(k, _)| py_eq(k, &key)) {
            Some(slot) => slot.1 = name,
            None => friendly.push((key, name)),
        }
    }
    let mut rows = Vec::new();
    for service in names {
        let Some(service) = as_str(&service) else {
            return Err(no_attr(&service, "startswith"));
        };
        if !service.starts_with("alexa_media_") || service == "alexa_media_last_called" {
            continue;
        }
        let slug = &service["alexa_media_".len()..];
        let entity = format!("media_player.{slug}");
        let label = friendly
            .iter()
            .find(|(k, _)| py_eq(k, &s(&entity)))
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        let mut row = obj(vec![
            ("entity", s(&entity)),
            ("notify", s(&format!("notify.{service}"))),
            ("label", label.clone()),
        ]);
        let refused = room_refusal(&s(""), &obj(vec![("entity", s(&entity)), ("label", label)]))?;
        if refused == Some("excluded") {
            continue;
        }
        set(&mut row, "group", Value::Bool(refused == Some("group")));
        if let Some((_, room)) = configured.iter().find(|(k, _)| py_eq(k, &s(&entity))) {
            set(&mut row, "room", Value::Str(room.clone()));
        }
        rows.push(row);
    }
    Ok(rows)
}

fn discover_alexa(rooms: &Value, out: &mut Out) -> R<i32> {
    let targets = index(rooms, "targets")?;
    let Value::Dict(items) = &targets else {
        return Err(no_attr(&targets, "items"));
    };
    let mut configured: Vec<(Value, Vec<u32>)> = Vec::new();
    for (name, t) in items {
        if get(t, "entity")?.is_some_and(|e| e.truthy()) {
            let entity = index(t, "entity")?;
            hashable(&entity)?;
            match configured.iter_mut().find(|(k, _)| py_eq(k, &entity)) {
                Some(slot) => slot.1 = name.clone(),
                None => configured.push((entity, name.clone())),
            }
        }
    }
    let ha = Ha::new(&obj(vec![("entity", s("media_player.none"))]))?;
    let fetched = (|| -> R<(Option<Value>, Option<Value>)> {
        let (_, services) = ha.request("GET", "/api/services", None, 15.0)?;
        let (_, states) = ha.request("GET", "/api/states", None, 15.0)?;
        Ok((services, states))
    })();
    let (services, states) = match fetched {
        Ok(found) => found,
        Err(Fail::Py(e)) => {
            return Ok(out.emit(
                &obj(vec![("ok", Value::Bool(false)), ("error", named(&e))]),
                3,
            ))
        }
        Err(exit) => return Err(exit),
    };
    let or_list = |v: Option<Value>| v.filter(|x| x.truthy()).unwrap_or(Value::List(Vec::new()));
    let rows = alexa_candidates(&or_list(services), &or_list(states), &configured)?;
    let is_group = |r: &Value| r.get("group").is_some_and(|g| g.truthy());
    let has_room = |r: &Value| r.get("room").is_some();
    Ok(out.emit(
        &obj(vec![
            ("ok", Value::Bool(true)),
            ("source", s("alexa_media")),
            ("voice", s("alexa")),
            (
                "known",
                Value::List(rows.iter().filter(|r| has_room(r)).cloned().collect()),
            ),
            (
                "candidates",
                Value::List(
                    rows.iter()
                        .filter(|r| !has_room(r) && !is_group(r))
                        .cloned()
                        .collect(),
                ),
            ),
            (
                "groups",
                Value::List(rows.iter().filter(|r| is_group(r)).cloned().collect()),
            ),
        ]),
        0,
    ))
}
