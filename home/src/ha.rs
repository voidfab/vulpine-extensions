//! The upstream: Home Assistant's REST half (`HomeAssistantRest`: one state read, one service call, the state list,
//! the service list) and its websocket (`HomeAssistant`: auth, `states()`, the registries, the exposed flags, the
//! logbook and history, then `changes()`), with the Python original's exceptions.

use crate::net::{self, PyErr, WebSocket};
use crate::py::{self, dict, get, getv, int, or_dict, s, text};
use crate::pyjson::{self, lossy, str_of, Value};

/// `ws_url(http_url)`: `https://` in any case is `wss://`. A bare `host:port` is plain, as it always was; any other
/// scheme is kept, and the dial refuses it.
pub fn ws_url(http_url: &str) -> String {
    let base = http_url.trim_end_matches('/');
    match base.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => {
            format!("wss://{rest}/api/websocket")
        }
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => {
            format!("ws://{rest}/api/websocket")
        }
        Some(_) => format!("{base}/api/websocket"),
        None => format!("ws://{base}/api/websocket"),
    }
}

// ---------------------------------------------------------------- REST

pub struct Rest {
    base: String,
    token: String,
    timeout: f64,
}

impl Rest {
    pub fn new(url: &str, token: &str) -> Rest {
        Rest {
            base: url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            timeout: 10.0,
        }
    }

    /// The same client with each call ended after `seconds` (camera-ptz: its two calls end inside the gateway's
    /// bound on the whole run, so a slow Home Assistant is a receipt and never a run killed between the calls).
    pub fn with_timeout(mut self, seconds: f64) -> Rest {
        self.timeout = seconds;
        self
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>, PyErr> {
        let data = body.map(|b| pyjson::dumps(b, None).into_bytes());
        let headers = [
            ("Authorization", format!("Bearer {}", self.token)),
            ("Content-Type", "application/json".to_string()),
        ];
        let url = format!("{}{path}", self.base);
        let raw = match net::urlopen(
            &url,
            method,
            &headers,
            data.as_deref(),
            self.timeout,
            crate::guard::MAX_HA_BODY_BYTES,
        ) {
            Ok((_, raw)) => raw,
            Err(e) if e.name == "HTTPError" => {
                let (code, body) = e.http.clone().unwrap_or((0, Vec::new()));
                if code == 404 && method == "GET" {
                    return Ok(None);
                }
                let raw_detail: String = String::from_utf8_lossy(&body).chars().take(200).collect();
                let detail = crate::guard::redact_secret(&raw_detail, &self.token);
                return Err(PyErr::new(
                    "PermissionError",
                    format!("upstream answered {code} for {method} {path}: {detail}"),
                ));
            }
            Err(e) => return Err(e),
        };
        if raw.is_empty() {
            return Ok(None);
        }
        py::loads_bytes(&raw).map(Some)
    }

    /// `state(entity)`: the state object, `None` on a 404.
    pub fn state(&self, entity: &str) -> Result<Option<Value>, PyErr> {
        if !crate::guard::safe_ha_segment(entity) {
            return Err(py::value_error("invalid Home Assistant entity id"));
        }
        self.request("GET", &format!("/api/states/{entity}"), None)
    }

    /// `states()`: every upstream state in one read.
    pub fn states(&self) -> Result<Vec<Value>, PyErr> {
        Ok(match self.request("GET", "/api/states", None)? {
            Some(Value::List(items)) => items,
            _ => Vec::new(),
        })
    }

    pub fn services(&self) -> Result<Option<Value>, PyErr> {
        self.request("GET", "/api/services", None)
    }

    /// `call(domain, service, data)`: the states the call changed.
    pub fn call(&self, domain: &str, service: &str, data: &Value) -> Result<Vec<Value>, PyErr> {
        if !crate::guard::safe_ha_segment(domain) || !crate::guard::safe_ha_segment(service) {
            return Err(py::value_error("invalid Home Assistant service path"));
        }
        Ok(
            match self.request(
                "POST",
                &format!("/api/services/{domain}/{service}"),
                Some(data),
            )? {
                Some(Value::List(items)) => items,
                _ => Vec::new(),
            },
        )
    }
}

// ---------------------------------------------------------------- the websocket

pub struct HomeAssistant {
    ws: WebSocket,
    pub upstream: String,
    id: i64,
}

fn recv_json(ws: &mut WebSocket) -> Result<Value, PyErr> {
    let text = ws.recv_text()?.unwrap_or_default();
    let text = if text.is_empty() {
        "{}".to_string()
    } else {
        text
    };
    py::loads(&str_of(&text))
}

impl HomeAssistant {
    /// `HomeAssistant(url, token, timeout)`: connect and authenticate.
    pub fn connect(url: &str, token: &str, timeout: f64) -> Result<HomeAssistant, PyErr> {
        let mut ws = WebSocket::open(&ws_url(url), timeout)?;
        let first = recv_json(&mut ws)?;
        if !matches!(get(&first, "type")?, Some(Value::Str(t)) if lossy(t) == "auth_required") {
            let safe = crate::guard::redact_secret(&pyjson::repr(&first), token);
            return Err(PyErr::new(
                "ConnectionError",
                format!("unexpected first message {safe}"),
            ));
        }
        let auth = dict(vec![("type", s("auth")), ("access_token", s(token))]);
        ws.send_text(&pyjson::dumps(&auth, None))?;
        let answer = recv_json(&mut ws)?;
        if !matches!(get(&answer, "type")?, Some(Value::Str(t)) if lossy(t) == "auth_ok") {
            let safe = crate::guard::redact_secret(&pyjson::repr(&answer), token);
            return Err(PyErr::new(
                "PermissionError",
                format!("upstream refused the token: {safe}"),
            ));
        }
        let version = getv(&answer, "ha_version")?;
        let upstream = if version.truthy() {
            format!("Home Assistant {}", text(&version))
        } else {
            "Home Assistant".to_string()
        };
        Ok(HomeAssistant {
            ws,
            upstream,
            id: 0,
        })
    }

    fn call(&mut self, payload: Vec<(&str, Value)>) -> Result<i64, PyErr> {
        self.id += 1;
        let mut items = vec![("id", int(self.id))];
        items.extend(payload);
        self.ws.send_text(&pyjson::dumps(&dict(items), None))?;
        Ok(self.id)
    }

    fn wait(&mut self, call_id: i64) -> Result<Value, PyErr> {
        for _ in 0..65_536 {
            let message = recv_json(&mut self.ws)?;
            let id_ok = matches!(get(&message, "id")?, Some(v) if py::py_eq(v, &int(call_id)));
            let is_result =
                matches!(get(&message, "type")?, Some(Value::Str(t)) if lossy(t) == "result");
            if id_ok && is_result {
                return Ok(message);
            }
        }
        Err(PyErr::new(
            "ConnectionError",
            "upstream sent too many messages without result",
        ))
    }

    /// `_result(payload)`: `message.get("result") or []`.
    pub fn result(&mut self, payload: Vec<(&str, Value)>) -> Result<Value, PyErr> {
        let call_id = self.call(payload)?;
        let message = self.wait(call_id)?;
        let result = getv(&message, "result")?;
        Ok(if result.truthy() {
            result
        } else {
            Value::List(Vec::new())
        })
    }

    /// `_result_or_raise(payload)`: an upstream refusal is a ValueError naming its code.
    pub fn result_or_raise(&mut self, payload: Vec<(&str, Value)>) -> Result<Value, PyErr> {
        let kind = payload
            .iter()
            .find(|(k, _)| *k == "type")
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null);
        let call_id = self.call(payload)?;
        let message = self.wait(call_id)?;
        if py::is_false(get(&message, "success")?) {
            let error = or_dict(get(&message, "error")?);
            let code = getv(&error, "code")?;
            return Err(py::value_error(format!(
                "upstream refused {}: {}",
                text(&kind),
                text(&code)
            )));
        }
        getv(&message, "result")
    }

    pub fn states(&mut self) -> Result<Value, PyErr> {
        self.result(vec![("type", s("get_states"))])
    }

    /// `registry()`: areas by id -> name, their floors, the floors, devices and entities by id.
    pub fn registry(&mut self) -> Result<Value, PyErr> {
        let areas = self.result(vec![("type", s("config/area_registry/list"))])?;
        let devices = self.result(vec![("type", s("config/device_registry/list"))])?;
        let entities = self.result(vec![("type", s("config/entity_registry/list"))])?;
        let floors = match self.result(vec![("type", s("config/floor_registry/list"))]) {
            Ok(f) => f,
            Err(e)
                if e.is_connection_error()
                    || e.is_oserror()
                    || e.is_value_error()
                    || e.name == "KeyError" =>
            {
                Value::List(Vec::new())
            }
            Err(e) => return Err(e),
        };
        let mut area_names = Vec::new();
        for a in py::iter(&areas)? {
            let id = py::index(&a, "area_id")?.clone();
            let name = getv(&a, "name")?;
            area_names.push((str_of(&text(&id)), if name.truthy() { name } else { id }));
        }
        let mut area_floors = Vec::new();
        for a in py::iter(&areas)? {
            if getv(&a, "floor_id")?.truthy() {
                let id = py::index(&a, "area_id")?;
                area_floors.push((str_of(&text(id)), py::index(&a, "floor_id")?.clone()));
            }
        }
        let mut floor_rows = Vec::new();
        for f in py::iter(&floors)? {
            if !matches!(f, Value::Dict(_)) || !getv(&f, "floor_id")?.truthy() {
                continue;
            }
            let id = py::index(&f, "floor_id")?.clone();
            let name = getv(&f, "name")?;
            let aliases_raw = getv(&f, "aliases")?;
            let aliases: Vec<Value> = if aliases_raw.truthy() {
                py::iter(&aliases_raw)?
                    .into_iter()
                    .filter(|a| matches!(a, Value::Str(_)))
                    .collect()
            } else {
                Vec::new()
            };
            floor_rows.push((
                str_of(&text(&id)),
                dict(vec![
                    ("name", if name.truthy() { name } else { id.clone() }),
                    ("aliases", Value::List(aliases)),
                ]),
            ));
        }
        let mut device_rows = Vec::new();
        for d in py::iter(&devices)? {
            let id = py::index(&d, "id")?;
            device_rows.push((str_of(&text(id)), d.clone()));
        }
        let mut entity_rows = Vec::new();
        for e in py::iter(&entities)? {
            let id = py::index(&e, "entity_id")?;
            entity_rows.push((str_of(&text(id)), e.clone()));
        }
        Ok(dict(vec![
            ("areas", dedupe(area_names)),
            ("area_floors", dedupe(area_floors)),
            ("floors", dedupe(floor_rows)),
            ("devices", dedupe(device_rows)),
            ("entities", dedupe(entity_rows)),
        ]))
    }

    /// `exposed(assistant)`: entity -> whether the upstream exposes it to its own assistant.
    pub fn exposed(&mut self) -> Result<Vec<(String, bool)>, PyErr> {
        let result = self.result(vec![("type", s("homeassistant/expose_entity/list"))])?;
        let table = match &result {
            Value::Dict(_) => result.get("exposed_entities").cloned(),
            _ => None,
        };
        let Some(Value::Dict(table)) = table else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (entity, flags) in table {
            if let Value::Dict(_) = flags {
                let on = flags.get("conversation").is_some_and(Value::truthy);
                out.push((lossy(&entity), on));
            }
        }
        Ok(out)
    }

    /// `changes()`: subscribe, then each `(entity, old, new)` until the upstream goes.
    pub fn subscribe(&mut self) -> Result<(), PyErr> {
        self.call(vec![
            ("type", s("subscribe_events")),
            ("event_type", s("state_changed")),
        ])?;
        self.ws.set_timeout(60.0);
        Ok(())
    }

    /// The next state change after `subscribe` (None never: the upstream closing is a ConnectionError).
    pub fn next_change(&mut self) -> Result<(String, Option<Value>, Value), PyErr> {
        loop {
            let text = match self.ws.recv_text() {
                Ok(t) => t,
                Err(e) if e.name == "timeout" => {
                    self.ws.send_control(0x9, b"vulpine")?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let Some(text) = text else {
                return Err(PyErr::new("ConnectionError", "upstream closed the socket"));
            };
            let message = py::loads(&str_of(&text))?;
            if !matches!(get(&message, "type")?, Some(Value::Str(t)) if lossy(t) == "event") {
                continue;
            }
            let event = or_dict(get(&message, "event")?);
            let data = or_dict(get(&event, "data")?);
            let entity = getv(&data, "entity_id")?;
            let new = getv(&data, "new_state")?;
            if !entity.truthy() || !new.truthy() {
                continue;
            }
            let old = getv(&data, "old_state")?;
            return Ok((
                text_of_key(&entity),
                Some(old).filter(|o| *o != Value::Null),
                new,
            ));
        }
    }
}

fn text_of_key(v: &Value) -> String {
    text(v)
}

/// A dict comprehension's result: a repeated key keeps its first position and its last value.
fn dedupe(rows: Vec<(Vec<u32>, Value)>) -> Value {
    let mut out: Vec<(Vec<u32>, Value)> = Vec::new();
    for (k, v) in rows {
        match out.iter_mut().find(|(kk, _)| *kk == k) {
            Some(slot) => slot.1 = v,
            None => out.push((k, v)),
        }
    }
    Value::Dict(out)
}
