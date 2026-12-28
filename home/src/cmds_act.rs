//! `vulpine-home act`: one act on one subject, `--confirmed` only on a proof the gateway minted.

use super::{print_receipt, Args};
use crate::group::{self, Extras};
use crate::home::load_map;
use crate::net::PyErr;
use crate::py::{get, s, set};
use crate::pyjson::Value;
use crate::Ctx;

pub(super) fn cmd_act(ctx: &mut Ctx, args: &Args) -> Result<i32, PyErr> {
    let home = load_map(ctx, &args.map)?;
    let policy = args.policy();
    let subject = args.str("subject").unwrap_or_default();
    let verb = args.str("verb").unwrap_or_default();
    let value = args.ns.float("value").map(Value::Float);
    let room = args.str("room");
    let code_s = args.str("confirm_code");
    let query = args.str("query");
    // `--confirmed` counts only with a code the gateway minted for this exact act.
    let unverified = crate::confirm_proof::check_act(
        args.flag("confirmed"),
        code_s.as_deref(),
        &subject,
        &verb,
        args.ns.float("value"),
        room.as_deref(),
        query.as_deref(),
    );
    let confirmed = args.flag("confirmed") && unverified.is_none();
    let (mut receipt, code) = group::act(
        ctx,
        &home,
        &subject,
        &verb,
        value,
        &policy,
        Extras {
            room: room.as_deref(),
            confirmed,
            confirm_code: code_s.as_deref().filter(|_| confirmed),
            query: query.as_deref(),
        },
    )?;
    if let Some(why) = unverified {
        if !get(&receipt, "ok")?.is_some_and(Value::truthy) {
            set(&mut receipt, "confirm_proof", s(why.as_str()));
        }
    }
    print_receipt(ctx, &receipt)?;
    Ok(code)
}
