//! `run`: the MQTT session loop, its reconnects and their log lines.

use super::*;

/// `mqtt_settings(path)`: the file's values (when it exists), the environment over them, the defaults.
pub(crate) fn mqtt_settings(path: &str) -> Result<EnvValues, PyErr> {
    let mut values = read_env_optional(path)?;
    for key in ["MQTT_HOST", "MQTT_PORT", "MQTT_USER", "MQTT_PASSWORD"] {
        if let Some(v) = env(key) {
            env_set(&mut values, str_of(key), str_of(&v));
        }
    }
    if env_get(&values, "MQTT_HOST").is_none() {
        env_set(&mut values, str_of("MQTT_HOST"), str_of(DEFAULT_MQTT_HOST));
    }
    if env_get(&values, "MQTT_PORT").is_none() {
        env_set(&mut values, str_of("MQTT_PORT"), str_of("1883"));
    }
    Ok(values)
}

/// `int(port)` then `MqttSubscriber`'s own range check: a port outside 1-65535 is the ValueError (an int of any
/// size, as in Python), so no connection is tried.
pub(crate) fn mqtt_port(text: &[u32]) -> Result<u16, PyErr> {
    let Some(digits) = pyjson::py_int(text) else {
        return Err(value_error(format!(
            "invalid literal for int() with base 10: {}",
            repr_str(text)
        )));
    };
    match digits
        .parse::<i64>()
        .ok()
        .and_then(|n| u16::try_from(n).ok())
    {
        Some(port) if port >= 1 => Ok(port),
        _ => Err(value_error(format!("mqtt: port out of range: {digits}"))),
    }
}

/// `validate_topic_prefix(prefix)`: the prefix a topic is built from, or the ValueError (empty, a leading or
/// trailing `/`, `//`, a wildcard, NUL, CR, LF or any white space).
pub(crate) fn validate_topic_prefix(prefix: &str) -> Result<&str, PyErr> {
    if prefix.is_empty()
        || prefix.starts_with('/')
        || prefix.ends_with('/')
        || prefix.contains("//")
        || prefix.contains(['#', '+', '\0', '\r', '\n'])
        || prefix.chars().any(|c| pyjson::is_py_space(u32::from(c)))
    {
        return Err(value_error(format!(
            "invalid MQTT topic prefix: {}",
            repr_str(&str_of(prefix))
        )));
    }
    Ok(prefix)
}

/// `MqttSubscriber.__init__`'s host rule: non-empty, no control or white space character.
fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && !host
            .chars()
            .any(|c| (c as u32) < 0x20 || c as u32 == 0x7F || pyjson::is_py_space(u32::from(c)))
}

/// `getattr(error, "errno", None)`: an OSError's `[Errno n]`, else None.
pub(crate) fn errno_of(e: &PyErr) -> Value {
    if !e.is_oserror() {
        return Value::Null;
    }
    e.msg
        .strip_prefix("[Errno ")
        .and_then(|r| r.split_once(']'))
        .and_then(|(n, _)| n.parse::<i64>().ok())
        .map_or(Value::Null, Value::int)
}

enum Session {
    Refused(PyErr),
    Lost(PyErr),
}

fn session(
    ctx: &mut Ctx,
    relay: &mut Relay,
    settings: &EnvValues,
    topic: &str,
    failures: &mut i64,
) -> Result<Session, Crash> {
    let get = |k: &str| env_get(settings, k).map(|v| pyjson::lossy(v));
    let host = get("MQTT_HOST").unwrap_or_default();
    let port_text = env_get(settings, "MQTT_PORT").cloned().unwrap_or_default();
    let classify = |e: PyErr| -> Result<Session, Crash> {
        if e.is_permission() {
            Ok(Session::Refused(e))
        } else if e.is_oserror() || e.is_value_error() {
            Ok(Session::Lost(e))
        } else {
            Err(Crash(e.last_line()))
        }
    };
    let port = match mqtt_port(&port_text) {
        Ok(p) => p,
        Err(e) => return classify(e),
    };
    let user = get("MQTT_USER");
    let password = get("MQTT_PASSWORD");
    if !host_ok(&host) {
        return classify(value_error(format!(
            "mqtt: invalid host: {}",
            repr_str(&str_of(&host))
        )));
    }
    if password.is_some() && user.is_none() {
        return classify(value_error("mqtt: password requires username"));
    }
    let mut client =
        match Subscriber::connect(&host, port, user.as_deref(), password.as_deref(), CLIENT_ID) {
            Ok(c) => c,
            Err(e) => return classify(e),
        };
    if let Err(e) = client.subscribe(&[topic.to_string()]) {
        return classify(e);
    }
    ctx.log(
        "connected",
        vec![
            ("topic", Value::str(topic)),
            ("reconnect", Value::Bool(*failures > 0)),
        ],
    );
    *failures = 0;
    loop {
        let (_topic, payload) = match client.next_message() {
            Ok(m) => m,
            Err(e) => return classify(e),
        };
        let outcome = relay.handle(ctx, &payload)?;
        if outcome.event != "skipped" {
            ctx.log(outcome.event, outcome.fields);
        }
    }
}

pub fn run(ctx: &mut Ctx, relay: &mut Relay, mqtt_env: &str, prefix: &str) -> Result<i32, Crash> {
    let topic = format!("{}/reviews", validate_topic_prefix(prefix)?);
    let mut failures: i64 = 0;
    loop {
        let settings = mqtt_settings(mqtt_env)?;
        match session(ctx, relay, &settings, &topic, &mut failures)? {
            Session::Refused(e) => {
                ctx.log("refused", vec![("reason", Value::str(&e.msg))]);
                return Ok(2);
            }
            Session::Lost(e) => {
                failures = failures.saturating_add(1);
                ctx.log(
                    "disconnected",
                    vec![
                        ("reason", Value::str(&e.name)),
                        ("errno", errno_of(&e)),
                        ("reconnects", Value::int(failures)),
                    ],
                );
                if ctx.max_reconnects != 0 && failures >= ctx.max_reconnects {
                    return Ok(3);
                }
                ctx.sleep(2f64.powi(failures.min(6) as i32).min(60.0));
            }
        }
    }
}
