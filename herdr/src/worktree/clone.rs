use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::time::{Duration, Instant};

use crate::courier::host;
use crate::pyjson::{self, Value};
use crate::standup::{pyos, Obj};

use super::git::{cps, take};

#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;
const CLONE_UNSUPPORTED_ERRNOS: [i32; 7] = [45, 102, 25, 18, 22, 1, 78];
const TARGET_CLONE_MIN_FREE_MB_DEFAULT: i64 = 2048;
const MISE_CANDIDATES: [&str; 3] = [
    "/run/current-system/sw/bin/mise",
    "/opt/homebrew/bin/mise",
    "/usr/local/bin/mise",
];

pub(crate) fn env_cps(name: &str) -> Option<Vec<u32>> {
    std::env::var_os(name).map(|v| host::surrogateescape(&v.into_vec()))
}

pub(crate) fn now_iso() -> String {
    // a fixed time that is not an int falls back to the clock
    let fixed = env_cps("VULPINE_WORKTREE_FIXED_TIME_MS")
        .filter(|v| !v.is_empty())
        .and_then(|v| pyjson::py_int(&v))
        .and_then(|lit| lit.parse::<i64>().ok());
    let at = match fixed {
        Some(ms) => pyos::from_ms(ms),
        None => pyos::wall_now(),
    };
    pyos::strftime_z(at)
}

fn expand_home() -> Vec<u32> {
    env_cps("HOME").unwrap_or_else(|| cps("~"))
}

pub(crate) fn ledger_path() -> Vec<u32> {
    if let Some(p) = env_cps("VULPINE_HANDOFFS_LEDGER").filter(|v| !v.is_empty()) {
        return p;
    }
    let home = expand_home();
    let parent = pyos::join(&home, &cps(".local/state"));
    pyos::join(&parent, &cps("vulpine/herdr-handoffs.jsonl"))
}

pub(crate) fn ledger_append(path: &[u32], row: &Value) -> Result<(), String> {
    let os_path = host::to_os(path);
    let parent = super::git::dirname(path);
    if !parent.is_empty() {
        let os_parent = host::to_os(&parent);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&os_parent)
            .map_err(|e| crate::os_error(&e, Some(&pyjson::lossy(&parent))))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&os_path)
        .map_err(|e| crate::os_error(&e, Some(&pyjson::lossy(path))))?;
    if !file
        .metadata()
        .map_err(|e| crate::os_error(&e, Some(&pyjson::lossy(path))))?
        .is_file()
    {
        return Err(crate::os_error(
            &std::io::Error::from_raw_os_error(libc::EINVAL),
            Some(&pyjson::lossy(path)),
        ));
    }
    // an existing ledger is owner-only again on every write (worktree.py's `os.fchmod(fd, 0o600)`)
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| crate::os_error(&e, Some(&pyjson::lossy(path))))?;
    let line = format!("{}\n", pyjson::dumps(row, true));
    file.write_all(line.as_bytes())
        .map_err(|e| crate::os_error(&e, Some(&pyjson::lossy(path))))?;
    Ok(())
}

pub(crate) fn trust_mise(path: &[u32]) -> bool {
    let has_mise = pyos::kind(&pyos::join(path, &cps("mise.toml"))) != (false, false)
        || pyos::kind(&pyos::join(path, &cps(".mise.toml"))) != (false, false);
    if !has_mise {
        return false;
    }
    let mise: Option<OsString> = match env_cps("VULPINE_WORKTREE_MISE") {
        Some(v) if v == cps("off") => None,
        Some(v) if !v.is_empty() => Some(host::to_os(&v)),
        _ => find_on_path("mise").or_else(|| {
            MISE_CANDIDATES
                .iter()
                .find(|c| std::path::Path::new(c).exists())
                .map(OsString::from)
        }),
    };
    let Some(mise) = mise else {
        return false;
    };
    let argv = [mise, OsString::from("trust"), host::to_os(path)];
    matches!(
        host::run_capture(&argv, &[], Duration::from_secs(15)),
        host::Captured::Done { code: 0, .. }
    )
}

fn find_on_path(bin: &str) -> Option<OsString> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() && host::executable(cand.as_os_str()) {
            return Some(cand.into_os_string());
        }
    }
    None
}

pub(crate) fn lexists(path: &[u32]) -> bool {
    let os = host::to_os(path);
    !os.as_bytes().contains(&0) && std::fs::symlink_metadata(&os).is_ok()
}

fn source_kind(path: &[u32]) -> &'static str {
    let os = host::to_os(path);
    if os.as_bytes().contains(&0) {
        return "unreadable";
    }
    match std::fs::symlink_metadata(&os) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                "symlink"
            } else if m.file_type().is_dir() {
                "dir"
            } else {
                "other"
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => "missing",
        Err(_) => "unreadable",
    }
}

fn min_free_bytes() -> i64 {
    let raw = env_cps("VULPINE_TARGET_CLONE_MIN_FREE_MB").unwrap_or_default();
    let mb = if pyjson::strip(&raw).is_empty() {
        TARGET_CLONE_MIN_FREE_MB_DEFAULT
    } else {
        pyjson::py_int(&raw)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(TARGET_CLONE_MIN_FREE_MB_DEFAULT)
    };
    mb.max(0).saturating_mul(1024 * 1024)
}

fn disk_free_bytes(path: &[u32]) -> Result<Option<i64>, String> {
    if let Some(fixed) = env_cps("VULPINE_WORKTREE_FIXED_FREE_BYTES").filter(|v| !v.is_empty()) {
        if fixed == cps("none") {
            return Ok(None);
        }
        // `max(0, int(fixed_free))`, None when it is not an int
        let Some(lit) = pyjson::py_int(&fixed) else {
            return Ok(None);
        };
        let val: i64 = lit
            .parse()
            .unwrap_or(if lit.starts_with('-') { 0 } else { i64::MAX });
        return Ok(Some(val.max(0)));
    }
    let os = host::to_os(path);
    let Ok(cstr) = CString::new(os.as_bytes()) else {
        return Ok(None);
    };
    // SAFETY: a zeroed statvfs is a valid value; every field is plain data.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is NUL-terminated and `stat` is ours for the whole call.
    let rc = unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) };
    if rc != 0 {
        return Ok(None);
    }
    let bavail = u128::from(stat.f_bavail);
    let frsize = u128::from(stat.f_frsize);
    let free = i64::try_from(bavail.saturating_mul(frsize)).unwrap_or(i64::MAX);
    Ok(Some(free))
}

#[cfg(target_os = "macos")]
fn call_clonefile(src: &[u32], dst: &[u32]) -> Result<(), i32> {
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }
    let s = CString::new(host::to_os(src).as_bytes()).map_err(|_nul_byte| libc::EINVAL)?;
    let d = CString::new(host::to_os(dst).as_bytes()).map_err(|_nul_byte| libc::EINVAL)?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    let rc = unsafe { clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    }
}

#[cfg(not(target_os = "macos"))]
fn call_clonefile(_src: &[u32], _dst: &[u32]) -> Result<(), i32> {
    Err(libc::ENOSYS)
}

fn strerror(errno: i32) -> String {
    let err = std::io::Error::from_raw_os_error(errno);
    let text = err.to_string();
    let suffix = format!(" (os error {errno})");
    text.strip_suffix(&suffix).unwrap_or(&text).to_string()
}

pub(crate) fn clone_target(root: &[u32], worktree: &[u32]) -> Result<Value, String> {
    let src = pyos::join(root, &cps("target"));
    let dst = pyos::join(worktree, &cps("target"));
    let same_device = {
        use std::os::unix::fs::MetadataExt;
        match (
            std::fs::metadata(host::to_os(root)),
            std::fs::metadata(host::to_os(worktree)),
        ) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            _ => false,
        }
    };
    let free = disk_free_bytes(worktree)?;
    let opt_raw = env_cps("VULPINE_WORKTREE_TARGET_CLONE").unwrap_or_else(|| cps("1"));
    let opt_out = matches!(
        pyjson::lossy(pyjson::strip(&opt_raw)).as_str(),
        "0" | "false" | "no" | "off"
    );
    let clonefile_available = cfg!(target_os = "macos");
    let kind = source_kind(&src);
    let dest_exists = lexists(&dst);
    let floor = min_free_bytes();

    let (mut action, mut reason) = if opt_out {
        ("skip", "disabled".to_string())
    } else if !cfg!(target_os = "macos") {
        ("skip", "not_darwin".to_string())
    } else if !clonefile_available {
        ("skip", "no_clonefile".to_string())
    } else if kind == "missing" {
        ("skip", "no_primary_target".to_string())
    } else if kind == "symlink" {
        ("skip", "primary_target_is_symlink".to_string())
    } else if kind != "dir" {
        ("skip", "primary_target_not_a_directory".to_string())
    } else if dest_exists {
        ("skip", "worktree_target_exists".to_string())
    } else if !same_device {
        ("skip", "different_volume".to_string())
    } else if free.is_none_or(|f| f < floor) {
        ("skip", "low_disk".to_string())
    } else {
        ("clone", "ok".to_string())
    };

    let mut rec = Obj::default();
    rec.set("action", Value::str(action));
    rec.set("reason", Value::str(&reason));
    rec.set("source", Value::Str(src.clone()));
    rec.set("dest", Value::Str(dst.clone()));
    rec.set(
        "free_mb",
        match free {
            Some(f) => Value::Int((f.div_euclid(1024 * 1024)).to_string()),
            None => Value::Null,
        },
    );
    if env_cps("CARGO_TARGET_DIR").is_some_and(|v| !v.is_empty()) {
        rec.set("cargo_target_dir_env", Value::Bool(true));
    }
    if action != "clone" {
        rec.set("action", Value::str("skipped"));
        return Ok(rec.into_value());
    }
    let started = Instant::now();
    let res = call_clonefile(&src, &dst);
    let elapsed_ms = if env_cps("VULPINE_WORKTREE_FIXED_TIME_MS").is_some_and(|v| !v.is_empty()) {
        0
    } else {
        i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
    };
    rec.set("elapsed_ms", Value::Int(elapsed_ms.to_string()));
    match res {
        Ok(()) => {
            rec.set("action", Value::str("cloned"));
        }
        Err(errno) => {
            let unsup = CLONE_UNSUPPORTED_ERRNOS.contains(&errno);
            action = if unsup { "skipped" } else { "failed" };
            reason = if unsup {
                "clone_unsupported".to_string()
            } else {
                strerror(errno)
            };
            rec.set("errno", Value::Int(errno.to_string()));
            rec.set("action", Value::str(action));
            rec.set("reason", Value::str(&reason));
            rec.set("dest_left_behind", Value::Bool(lexists(&dst)));
        }
    }
    let _ = take;
    Ok(rec.into_value())
}
