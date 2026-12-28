//! A light may flap unavailable in Home Assistant every few minutes and be back within a
//! second or two. A subject that reads unavailable gets one bounded wait (3 s, its state read every 250 ms) before the
//! act refuses it; an available subject waits 0 ms (the state it was read in is returned untouched).

use crate::ha::Rest;
use crate::net::PyErr;
use crate::py::{s, set, text};
use crate::pyjson::Value;
use crate::Ctx;

use super::{refuse, Step};

const WAIT_S: f64 = 3.0;
const POLL_S: f64 = 0.25;

pub(super) fn is_unavailable(raw: &Value) -> bool {
    text(raw.get("state").unwrap_or(&Value::Null)) == "unavailable"
}

/// The state to act on: `raw` when it is available, else the first available read within the wait, else the last
/// read (still unavailable, or `raw` itself if the subject vanished).
pub(super) fn wait_for_return(
    ctx: &mut Ctx,
    rest: &Rest,
    entity: &str,
    mut raw: Value,
) -> Result<Value, PyErr> {
    if !is_unavailable(&raw) {
        return Ok(raw);
    }
    let deadline = ctx.clock.monotonic() + WAIT_S;
    while is_unavailable(&raw) && ctx.clock.monotonic() < deadline {
        ctx.clock.sleep(POLL_S);
        match rest.state(entity)? {
            Some(next) => raw = next,
            None => break,
        }
    }
    Ok(raw)
}

/// Home Assistant says the subject cannot answer, so the
/// act refuses before any call.
pub(super) fn refusal(b: &mut Value, subject: &str, before: Value) -> Step {
    set(b, "before", before);
    refuse(
        b,
        vec![
            ("error", s(&format!("{subject} is unavailable upstream"))),
            ("reason", s("unavailable")),
        ],
    );
    Step::Done(1)
}
