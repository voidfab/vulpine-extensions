//! verify.py's `verify()`: the layers over a decoded report and the worktree's git facts, the verdict and its
//! provenance, the outcome and the spoken `say` line, key for key and word for
//! word. A layer is built as the Python dict it is (insertion order is the output's order).

use super::evidence::{self, Contract, ASSERTED_KINDS, PATH_KINDS};
use super::{cps, dict, Changes, Facts, Py};
use crate::courier::host;
use crate::pyjson::{self, Value};
use crate::standup::pyos;
use crate::verdict::Outcome;

fn s(text: &str) -> Value {
    Value::str(text)
}

fn strs(items: &[Vec<u32>]) -> Value {
    Value::List(items.iter().map(|p| Value::Str(p.clone())).collect())
}

fn int(n: usize) -> Value {
    Value::Int(n.to_string())
}

/// `posixpath.relpath(path, start)` for an absolute `path` and a non-empty `start`.
fn relpath(path: &[u32], start: &[u32]) -> Vec<u32> {
    let parts = |p: &[u32]| -> Vec<Vec<u32>> {
        pyos::abspath(p)
            .split(|&c| c == 0x2F)
            .filter(|x| !x.is_empty())
            .map(<[u32]>::to_vec)
            .collect()
    };
    let (from, to) = (parts(start), parts(path));
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut rel: Vec<Vec<u32>> = vec![cps(".."); from.len() - common];
    rel.extend(to[common..].iter().cloned());
    if rel.is_empty() {
        return cps(".");
    }
    rel.join(&0x2F)
}

/// `relative_to(cwd, path)`: an absolute path relative to the report's cwd, any other kept as it is.
fn relative_to(cwd: &[u32], path: &[u32]) -> Vec<u32> {
    if path.first() == Some(&0x2F) {
        relpath(path, cwd)
    } else {
        path.to_vec()
    }
}

/// `os.path.lexists(path)`: false on any error, an embedded NUL included.
fn lexists(path: &[u32]) -> bool {
    let os = host::to_os(path);
    !std::os::unix::ffi::OsStrExt::as_bytes(os.as_os_str()).contains(&0)
        && std::fs::symlink_metadata(&os).is_ok()
}

/// verify.py's `rel_safe`: a relative path with no backslash, NUL or `..` segment.
fn rel_safe(rel: &[u32]) -> bool {
    !rel.is_empty()
        && rel.first() != Some(&0x2F)
        && !rel.contains(&0x5C)
        && !rel.contains(&0)
        && !rel.split(|&c| c == 0x2F).any(|seg| seg == [0x2E, 0x2E])
}

/// `_safe_cwd(cwd)`: a non-empty folder path with no NUL.
pub(crate) fn safe_cwd(cwd: &[u32]) -> bool {
    !cwd.is_empty() && !cwd.contains(&0) && pyos::kind(cwd).0
}

fn has(changed: &Changes, path: &[u32]) -> bool {
    changed.iter().any(|(p, _)| p == path)
}

/// matched / partial / mismatch from how many named paths hit and missed.
fn split3(hits: usize, misses: usize) -> &'static str {
    if misses == 0 {
        "matched"
    } else if hits > 0 {
        "partial"
    } else {
        "mismatch"
    }
}

/// The acceptance_contract layer, with what the verdict and the say read back from it.
struct ContractLayer {
    result: &'static str,
    value: Value,
    changed: Vec<Vec<u32>>,
    unchanged: Vec<Vec<u32>>,
    commands: Vec<(Vec<u32>, &'static str)>,
}

fn contract_layer(
    contract: Option<&Contract>,
    report: &Value,
    changed: Option<&Changes>,
) -> Py<ContractLayer> {
    let simple = |result: &'static str, reason: Option<&str>| {
        let mut pairs = vec![("result", s(result))];
        if let Some(r) = reason {
            pairs.push(("reason", s(r)));
        }
        ContractLayer {
            result,
            value: dict(pairs),
            changed: Vec::new(),
            unchanged: Vec::new(),
            commands: Vec::new(),
        }
    };
    let (files, commands) = match contract {
        None => return Ok(simple("none", None)),
        Some(Contract::Unreadable) => {
            return Ok(simple("unavailable", Some("contract unreadable")))
        }
        Some(Contract::Read { files, commands }) => (files, commands),
    };
    if changed.is_none() && !files.is_empty() {
        return Ok(simple("unavailable", Some("cwd is not a checkout")));
    }
    let cwd = evidence::str_or(report.get("cwd"), "");
    let touched: Vec<Vec<u32>> = changed
        .map(|c| c.iter().map(|(p, _)| relative_to(&cwd, p)).collect())
        .unwrap_or_default();
    let files_changed: Vec<Vec<u32>> = files
        .iter()
        .filter(|f| touched.iter().any(|t| evidence::same_path(t, f)))
        .cloned()
        .collect();
    let files_unchanged: Vec<Vec<u32>> = files
        .iter()
        .filter(|f| !files_changed.contains(f))
        .cloned()
        .collect();
    let states = evidence::command_states(commands, report)?;
    let any = |want: &str| states.iter().any(|(_, st)| *st == want);
    let result = if !files_unchanged.is_empty() || any("failed") {
        "failed"
    } else if any("not_run") {
        "not_run"
    } else if any("listed") {
        "asserted"
    } else {
        "met"
    };
    let value = dict(vec![
        ("result", s(result)),
        (
            "files",
            dict(vec![
                ("changed", strs(&files_changed)),
                ("unchanged", strs(&files_unchanged)),
            ]),
        ),
        (
            "commands",
            Value::List(
                states
                    .iter()
                    .map(|(c, st)| dict(vec![("command", Value::Str(c.clone())), ("state", s(st))]))
                    .collect(),
            ),
        ),
    ]);
    Ok(ContractLayer {
        result,
        value,
        changed: files_changed,
        unchanged: files_unchanged,
        commands: states,
    })
}

const RECORDED_FIELDS: [&str; 8] = [
    "mission",
    "head_sha",
    "base_sha",
    "dirty",
    "dirty_paths",
    "agent_kind",
    "provider",
    "model",
];

fn recorded_fields(report: &Value) -> Value {
    dict(
        RECORDED_FIELDS
            .iter()
            .map(|k| {
                let v = match report.get(k) {
                    Some(v @ (Value::Str(_) | Value::Bool(_) | Value::Int(_))) => v.clone(),
                    _ => Value::Null,
                };
                (*k, v)
            })
            .collect(),
    )
}

fn head_layer(report: &Value, now: Option<&[u32]>) -> Value {
    let Some(Value::Str(recorded)) = report.get("head_sha").filter(|v| v.truthy()) else {
        return dict(vec![("result", s("none"))]);
    };
    let rec = Value::Str(recorded.clone());
    match now {
        None => dict(vec![("result", s("unavailable")), ("head_sha", rec)]),
        Some(n) if n == recorded.as_slice() => {
            dict(vec![("result", s("matched")), ("head_sha", rec)])
        }
        Some(n) => dict(vec![
            ("result", s("moved")),
            ("head_sha", rec),
            ("now", Value::Str(n.to_vec())),
        ]),
    }
}

/// `re.search("interrupt|abort|cancel", text, re.IGNORECASE)`: ASCII case folding, plus the two letters `re` also
/// folds onto `i` (U+0130, U+0131).
fn interrupted_subtype(text: &[u32]) -> bool {
    let fold = |c: u32| match c {
        0x130 | 0x131 => 0x69,
        0x41..=0x5A => c + 0x20,
        _ => c,
    };
    let folded: Vec<u32> = text.iter().map(|&c| fold(c)).collect();
    ["interrupt", "abort", "cancel"]
        .iter()
        .any(|w| evidence::contains(&folded, &cps(w)))
}

fn interruption(report: &Value, envelope: Option<&Value>, recorded: &str) -> Option<&'static str> {
    if report.get("interrupted") == Some(&Value::Bool(true)) {
        return Some("report_interrupted");
    }
    if let Some(env) = envelope {
        let subtype = env
            .get("subtype")
            .filter(|v| v.truthy())
            .map_or_else(Vec::new, crate::courier::pyval::str_value);
        if env.get("type") == Some(&s("result")) && interrupted_subtype(&subtype) {
            return Some("result_interrupted");
        }
    }
    (recorded == "interrupted").then_some("last_check_interrupted")
}

fn classify_outcome(
    status: &[u32],
    verdict: &str,
    interrupted: Option<&str>,
    fail: &[&str],
) -> (Value, bool) {
    let (result, reason) = if let Some(why) = interrupted {
        ("interrupted", s(why))
    } else if verdict == "done_disputed" {
        let why = if fail.contains(&"result_envelope") {
            "result_is_error"
        } else {
            "disputed"
        };
        ("failed", s(why))
    } else if verdict == "done_verified" {
        ("succeeded", s("verified"))
    } else if verdict == "done_unverified" {
        ("not_done", s("unverified"))
    } else {
        ("not_done", Value::Str(status.to_vec()))
    };
    let unverified = reason == s("unverified");
    (
        dict(vec![("result", s(result)), ("reason", reason)]),
        unverified,
    )
}

pub fn verify(report: &Value, facts: &Facts, contract: Option<&Contract>) -> Py<Value> {
    let status = evidence::str_or(report.get("status"), "incomplete");
    let done = status == cps("done");
    let items: Vec<Value> = evidence::iter_or_empty(report.get("evidence"))?
        .into_iter()
        .filter(|e| matches!(e, Value::Dict(_)))
        .collect();
    let cwd = evidence::str_or(report.get("cwd"), "");
    let changed = facts.changed.as_ref();
    let mut layers: Vec<(&str, Value)> = Vec::new();
    let mut fail: Vec<&str> = Vec::new();
    let mut pass: Vec<&str> = Vec::new();

    let claimed = evidence::claimed_paths(report)?;
    let mut missing: Vec<Vec<u32>> = Vec::new();
    let changed_files = match changed {
        None => dict(vec![
            ("result", s("unavailable")),
            ("reason", s("cwd is not a checkout")),
        ]),
        Some(_) if claimed.is_empty() => dict(vec![("result", s("none"))]),
        Some(ch) => {
            let mut matched = Vec::new();
            for p in &claimed {
                let rel = relative_to(&cwd, p);
                let keep = rel.iter().rposition(|&c| c != 0x2F).map_or(0, |e| e + 1);
                let mut prefix = rel[..keep].to_vec();
                prefix.push(0x2F);
                let hit =
                    has(ch, &rel) || ch.iter().any(|(k, _)| *k == rel || k.starts_with(&prefix));
                if hit {
                    matched.push(rel);
                } else {
                    missing.push(rel);
                }
            }
            let result = split3(matched.len(), missing.len());
            match result {
                "matched" => pass.push("changed_files"),
                _ => fail.push("changed_files"),
            }
            dict(vec![
                ("result", s(result)),
                ("matched", strs(&matched)),
                ("missing", strs(&missing)),
            ])
        }
    };
    layers.push(("changed_files", changed_files));

    let diff = changed.map(|ch| (ch.len(), ch.iter().filter(|(_, m)| *m == 'C').count()));
    layers.push((
        "diff_present",
        match diff {
            None => dict(vec![("result", s("unavailable"))]),
            Some((n, committed)) => dict(vec![
                ("result", s(if n > 0 { "yes" } else { "no" })),
                ("changed_paths", int(n)),
                ("committed", int(committed)),
            ]),
        },
    ));

    let accepted = evidence::acceptance_paths(report)?;
    let contract = contract_layer(contract, report, changed)?;
    layers.push(("acceptance_contract", contract.value.clone()));
    let contracted = !matches!(contract.result, "none" | "unavailable");
    let mut absent: Vec<Vec<u32>> = Vec::new();
    let acceptance = if contracted {
        dict(vec![
            ("result", s("none")),
            ("superseded_by", s("acceptance_contract")),
        ])
    } else if changed.is_none() {
        dict(vec![(
            "result",
            s(if accepted.is_empty() {
                "none"
            } else {
                "unavailable"
            }),
        )])
    } else if accepted.is_empty() {
        dict(vec![("result", s("none"))])
    } else {
        let ch = changed.map_or(&[][..], Vec::as_slice);
        let mut present = Vec::new();
        for p in &accepted {
            let rel = relative_to(&cwd, p);
            let hit = ch.iter().any(|(k, _)| *k == rel)
                || (rel_safe(&rel) && safe_cwd(&cwd) && lexists(&pyos::join(&cwd, &rel)));
            if hit {
                present.push(rel);
            } else {
                absent.push(rel);
            }
        }
        let result = split3(present.len(), absent.len());
        match result {
            "matched" => pass.push("acceptance_files"),
            _ => fail.push("acceptance_files"),
        }
        dict(vec![
            ("result", s(result)),
            ("present", strs(&present)),
            ("absent", strs(&absent)),
        ])
    };
    layers.push(("acceptance_files", acceptance));

    let staged_named = items
        .iter()
        .any(|e| e.get("kind") == Some(&s("no-staged-files")));
    let staged = match (staged_named, facts.staged) {
        (false, _) => dict(vec![("result", s("none"))]),
        (true, None) => dict(vec![("result", s("unavailable"))]),
        (true, Some(n)) => {
            if n == 0 {
                pass.push("staged_claim");
            } else {
                fail.push("staged_claim");
            }
            dict(vec![
                ("result", s(if n == 0 { "matched" } else { "mismatch" })),
                ("staged", int(n)),
            ])
        }
    };
    layers.push(("staged_claim", staged));

    let mut asserted = Vec::new();
    for e in &items {
        if evidence::in_set(e.get("kind"), &ASSERTED_KINDS)? {
            asserted.push(e.get("kind").cloned().unwrap_or(Value::Null));
        }
    }
    layers.push((
        "commands_run",
        dict(vec![
            (
                "result",
                s(if asserted.is_empty() {
                    "none"
                } else {
                    "asserted"
                }),
            ),
            ("kinds", Value::List(asserted.clone())),
        ]),
    ));
    let (recorded, run_layer, checks) = evidence::run_evidence(report)?;
    layers.push(("run_evidence", run_layer));
    layers.push(("head", head_layer(report, facts.head_now.as_deref())));

    match contract.result {
        "failed" => fail.push("acceptance_contract"),
        "met" | "asserted" | "not_run" if !contract.changed.is_empty() => {
            pass.push("acceptance_contract")
        }
        _ => {}
    }
    if done && recorded == "failed" {
        fail.push("run_evidence");
    }
    if done && diff.is_some_and(|(n, _)| n == 0) {
        let mut path_kind = false;
        for e in &items {
            if evidence::in_set(e.get("kind"), &PATH_KINDS)? {
                path_kind = true;
                break;
            }
        }
        if path_kind {
            fail.push("diff_present");
        }
    }
    let envelope = report.get("result").filter(|v| matches!(v, Value::Dict(_)));
    let interrupted = interruption(report, envelope, recorded);
    let is_error = envelope.is_some_and(|e| e.get("is_error") == Some(&Value::Bool(true)));
    if done && interrupted.is_none() && is_error {
        fail.push("result_envelope");
    }

    let (mut verdict, provenance) = if interrupted.is_some() && done {
        ("incomplete".to_string(), "recorded")
    } else if !done {
        (pyjson::lossy(&status), "reported")
    } else if !fail.is_empty() {
        ("done_disputed".to_string(), "deterministic")
    } else if !pass.is_empty() {
        ("done_verified".to_string(), "deterministic")
    } else if recorded == "passed" {
        ("done_unverified".to_string(), "recorded")
    } else if !asserted.is_empty() {
        ("done_unverified".to_string(), "asserted")
    } else {
        ("done_unverified".to_string(), "none")
    };
    let not_run: Vec<Vec<u32>> = contract
        .commands
        .iter()
        .filter(|(_, st)| *st == "not_run")
        .map(|(c, _)| c.clone())
        .collect();
    if verdict == "done_verified" && !not_run.is_empty() {
        verdict = "done_unverified".to_string();
    }

    let mut say: Vec<u32> = if verdict == "done_disputed"
        && fail.contains(&"acceptance_contract")
        && !fail.contains(&"result_envelope")
    {
        if contract.unchanged.is_empty() {
            let failed: Vec<Vec<u32>> = contract
                .commands
                .iter()
                .filter(|(_, st)| *st == "failed")
                .map(|(c, _)| c.clone())
                .collect();
            let mut line = cps("it says done but the acceptance check ");
            line.extend(evidence::spoken_commands(&failed));
            line.extend(cps(" failed in its run"));
            line
        } else {
            cps(&format!(
                "it says done but {} file(s) the acceptance contract names show no change",
                contract.unchanged.len()
            ))
        }
    } else if verdict == "done_unverified" && !not_run.is_empty() && done && interrupted.is_none() {
        let mut line = cps("it says done but its report does not show the acceptance check ");
        line.extend(evidence::spoken_commands(&not_run));
        line.extend(cps(" run"));
        line
    } else if verdict == "done_verified" {
        let (n, committed) = diff.unwrap_or((0, 0));
        cps(if committed > 0 && committed == n {
            "the changes it named are really committed on its branch"
        } else {
            "the changes it named are really in the worktree"
        })
    } else if interrupted.is_some() {
        cps("it was interrupted before it finished, so it is not done")
    } else if verdict == "done_disputed" {
        cps(&if fail.contains(&"result_envelope") {
            "it says done but its run ended in an error".to_string()
        } else if fail.contains(&"run_evidence") && missing.is_empty() && absent.is_empty() {
            "it says done but the checks it ran after its last edit failed".to_string()
        } else if !absent.is_empty() {
            format!(
                "it says done but {} file(s) the acceptance names are not there",
                absent.len()
            )
        } else if !missing.is_empty() {
            format!(
                "it says done but {} file(s) it named show no change",
                missing.len()
            )
        } else {
            "it says done but the worktree has no changes".to_string()
        })
    } else if verdict == "done_unverified" && provenance == "recorded" {
        cps("it says done and its recorded checks passed after its last edit")
    } else if verdict == "done_unverified" {
        cps(if asserted.is_empty() {
            "it says done with no checkable evidence"
        } else {
            "it says done; it asserts tests ran but nothing here can confirm that"
        })
    } else {
        let mut line = cps("it reports ");
        line.extend_from_slice(&status);
        line
    };
    if done && recorded == "no_verdict" {
        let fresh: Vec<Outcome> = checks
            .iter()
            .filter(|c| c.fresh)
            .map(|c| c.verdict)
            .collect();
        let mut reasons = Vec::new();
        if fresh.contains(&Outcome::Empty) {
            reasons.push("ran zero tests");
        }
        if fresh.contains(&Outcome::Environmental) {
            reasons.push("could not run (command not found)");
        }
        if fresh.contains(&Outcome::Interrupted) {
            reasons.push("were cut off");
        }
        say.extend(cps(&format!(
            "; its checks after the last edit {}",
            reasons.join(" or ")
        )));
    }
    let (outcome, unverified) = classify_outcome(&status, &verdict, interrupted, &fail);
    if unverified {
        say.extend(cps(", so it counts as not done"));
    }
    let mut fails: Vec<&str> = fail.clone();
    fails.sort_unstable();
    fails.dedup();
    // a non-done verdict is the status itself (kept as code points: it may carry a lone surrogate)
    let verdict_value = if done {
        s(&verdict)
    } else {
        Value::Str(status.clone())
    };
    Ok(dict(vec![
        ("ok", Value::Bool(true)),
        ("status", Value::Str(status.clone())),
        ("verdict", verdict_value),
        ("provenance", s(provenance)),
        ("outcome", outcome),
        (
            "deterministic_pass",
            Value::List(pass.iter().map(|p| s(p)).collect()),
        ),
        (
            "deterministic_fail",
            Value::List(fails.iter().map(|p| s(p)).collect()),
        ),
        ("recorded", recorded_fields(report)),
        ("layers", dict(layers)),
        ("say", Value::Str(crate::scrub::sanitize(&say))),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(path: &str, start: &str) -> String {
        pyjson::lossy(&relpath(&cps(path), &cps(start)))
    }

    #[test]
    fn relpath_is_posixpath_relpath() {
        assert_eq!(rel("/a/b/c.txt", "/a/b"), "c.txt");
        assert_eq!(rel("/etc/hosts.txt", "/a/b"), "../../etc/hosts.txt");
        assert_eq!(rel("/a/b", "/a/b/"), ".");
        assert_eq!(rel("/a/./b/../c", "//a"), "c");
    }

    #[test]
    fn the_subtype_search_folds_like_re() {
        assert!(interrupted_subtype(&cps("UserAbort")));
        assert!(interrupted_subtype(&cps("\u{130}nterrupted")));
        assert!(interrupted_subtype(&cps("\u{131}nterrupt")));
        assert!(!interrupted_subtype(&cps("success")));
    }
}
