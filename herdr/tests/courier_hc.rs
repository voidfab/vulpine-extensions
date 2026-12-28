//! `vulpine-herdr courier deliver` with an `hc` terminal address. A fake `hc` (a shell script first on PATH) records
//! its arguments; no herdr is involved.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use vulpine_helper_support::best_effort;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("courier-hc-{name}-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_hc(dir: &Path, get_json: &str, send_code: i32) -> PathBuf {
    let path = dir.join("hc");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{log}\"\ncase \"$1\" in\n  get) printf '%s\\n' '{get_json}' ;;\n  send) exit {send_code} ;;\nesac\n",
        log = dir.join("hc.log").display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn room(dir: &Path, pane: &str, group: Option<&str>) {
    let group = group.map_or(String::new(), |g| format!(", \"group\": \"{g}\""));
    fs::write(
        dir.join("room.jsonl"),
        format!(
            "{{\"kind\": \"operator_note\", \"text\": \"run the suite\", \"held_for\": [\"{pane}\"], \"at\": \"2026-12-15T10:00:00Z\", \"from\": \"operator\", \"delivered_to\": []{group}}}\n"
        ),
    )
    .unwrap();
}

fn courier(dir: &Path, hc: Option<&Path>, pane: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vulpine-herdr"));
    cmd.args(["courier", "deliver", "--pane", pane, "--room-file"])
        .arg(dir.join("room.jsonl"))
        .arg("--state-file")
        .arg(dir.join("state.json"))
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir);
    if let Some(hc) = hc {
        let mut path = hc.parent().unwrap().as_os_str().to_os_string();
        path.push(":/usr/bin:/bin");
        cmd.env("PATH", path);
    }
    cmd.output().unwrap()
}

fn receipt(out: &Output) -> serde_json::Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.lines().last().unwrap_or("{}")).unwrap_or_default()
}

#[test]
fn a_host_qualified_pane_is_served_through_hc_send() {
    let dir = scratch("serve");
    let hc = fake_hc(&dir, "{\"address\":\"laptop/t11\",\"cwd\":\"/w\"}", 0);
    room(&dir, "laptop/t11", None);
    let got = receipt(&courier(&dir, Some(&hc), "laptop/t11"));
    assert_eq!(got["ok"], true, "{got}");
    assert_eq!(got["delivered"], 1);
    assert_eq!(got["remaining"], 0);
    assert_eq!(got["pane"], "laptop/t11");
    let log = fs::read_to_string(dir.join("hc.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines[0], "get --json laptop/t11");
    assert_eq!(
        lines[1],
        "send laptop/t11 <vulpine from=\"operator\" via=\"courier\">[room note from the operator, held while you worked] run the suite</vulpine>"
    );
    assert!(!log.contains("--force"));
    // The lock file name never nests a folder for the slash.
    assert!(fs::read_dir(&dir).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with("laptop_t11.lock")));
    // A second run finds the ledger remembering the note.
    let again = receipt(&courier(&dir, Some(&hc), "laptop/t11"));
    assert_eq!(again["delivered"], 0);
    assert_eq!(again["remaining"], 0);
}

#[test]
fn a_local_hc_address_works_too_and_a_failed_send_counts_a_failure() {
    let dir = scratch("local");
    let hc = fake_hc(&dir, "{\"address\":\"t7\",\"cwd\":\"/w\"}", 1);
    room(&dir, "t7", None);
    let got = receipt(&courier(&dir, Some(&hc), "t7"));
    assert_eq!(got["ok"], true, "{got}");
    assert_eq!(got["delivered"], 0);
    assert_eq!(got["remaining"], 1);
    assert_eq!(got["failures"], 1);
}

#[test]
fn the_group_rule_reads_the_hc_terminals_cwd() {
    let dir = scratch("group");
    let hc = fake_hc(
        &dir,
        "{\"cwd\":\"/a\",\"foreground\":{\"cwd\":\"/w/src/x/other-workbenches/task\"}}",
        0,
    );
    room(&dir, "laptop/t11", Some("other"));
    let got = receipt(&courier(&dir, Some(&hc), "laptop/t11"));
    assert_eq!(got["delivered"], 1, "{got}");
}

#[test]
fn an_hc_terminal_hc_does_not_know_and_a_missing_hc_are_typed_refusals() {
    let dir = scratch("gone");
    let hc = fake_hc(&dir, "{\"error\":{\"kind\":\"not_found\"}}", 0);
    room(&dir, "laptop/t11", None);
    assert_eq!(
        receipt(&courier(&dir, Some(&hc), "laptop/t11"))["error"],
        "hc_terminal_unknown"
    );
    let none = scratch("nohc");
    room(&none, "laptop/t11", None);
    // With no hc on PATH: hc_not_found, or (a host with hc at a fixed install spot) that hc's own answer.
    let error = receipt(&courier(&none, None, "laptop/t11"))["error"].clone();
    assert!(
        error == "hc_not_found" || error == "hc_terminal_unknown",
        "{error}"
    );
}

#[test]
fn genuinely_malformed_ids_are_still_refused_and_nothing_is_spawned() {
    let dir = scratch("bad");
    let hc = fake_hc(&dir, "{\"cwd\":\"/w\"}", 0);
    for bad in [
        "",
        "/t7",
        "laptop/",
        "laptop/t",
        "a/b/t7",
        "../t7",
        "laptop/t7;rm",
        "laptop/t7 ",
        "laptop//t7",
        "w1:pA/t7",
        "laptop/T7",
    ] {
        room(&dir, bad, None);
        let got = receipt(&courier(&dir, Some(&hc), bad));
        assert_eq!(got["ok"], false, "{bad:?}");
        assert_eq!(got["error"], "pane_malformed", "{bad:?}");
    }
    assert!(!dir.join("hc.log").exists(), "hc ran for a malformed id");
}
