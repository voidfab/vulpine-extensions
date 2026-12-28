//! `describe --event <id> --clip`: the event's recording fetched read-only into an owner-only folder
//! (`<root>/<id>/clip.mp4`, never inside a checkout) and sampled to N JPEGs at the middles of N equal slices with
//! ffmpeg. No model is asked (`model: null`).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};

use vulpine_home::net::{file_err, os_err, PyErr};
use vulpine_home::py;
use vulpine_home::pyjson::Value;

use crate::camera::Env;
use crate::frames::portable;
use crate::hops::Frigate;
use crate::proc::{self, tool_failed};
use crate::{caught, cut, s, Ctx, Py};
use vulpine_helper_support::best_effort;

pub const CLIP_FRAMES_MAX: i64 = 32;
const CLIP_BYTES_CEILING: usize = 512 * 1024 * 1024;
static CLIP_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `parse_duration(banner)`: seconds from ffmpeg's `Duration: HH:MM:SS.ss` line.
pub fn parse_duration(banner: &str) -> Option<f64> {
    let digits = |s: &[char], at: usize| s[at..].iter().take_while(|c| c.is_ascii_digit()).count();
    let chars: Vec<char> = banner.chars().collect();
    let needle: Vec<char> = "Duration:".chars().collect();
    let mut from = 0;
    while from + needle.len() <= chars.len() {
        if chars[from..from + needle.len()] != needle[..] {
            from += 1;
            continue;
        }
        let mut at = from + needle.len();
        while at < chars.len() && vulpine_home::py::is_space(chars[at]) {
            at += 1;
        }
        let h = digits(&chars, at);
        let ok = h > 0
            && chars.get(at + h) == Some(&':')
            && digits(&chars, at + h + 1) >= 2
            && chars.get(at + h + 3) == Some(&':')
            && digits(&chars, at + h + 4) >= 2;
        if ok {
            let hours: String = chars[at..at + h].iter().collect();
            let minutes: String = chars[at + h + 1..at + h + 3].iter().collect();
            let mut end = at + h + 6;
            let mut seconds: String = chars[at + h + 4..end].iter().collect();
            if chars.get(end) == Some(&'.') && digits(&chars, end + 1) > 0 {
                let frac = digits(&chars, end + 1);
                seconds.extend(&chars[end..end + 1 + frac]);
                end += 1 + frac;
            }
            let _ = end;
            let total = hours.parse::<f64>().ok()? * 3600.0
                + minutes.parse::<f64>().ok()? * 60.0
                + seconds.parse::<f64>().ok()?;
            return total.is_finite().then_some(total);
        }
        from += 1;
    }
    None
}

/// `sample_times(duration_s, count)`.
pub fn sample_times(duration: f64, count: i64) -> Vec<f64> {
    let count = count.clamp(1, CLIP_FRAMES_MAX);
    if !duration.is_finite() || duration <= 0.0 {
        return vec![0.0];
    }
    let step = duration / count as f64;
    (0..count)
        .map(|i| py::py_round_n(step * (i as f64 + 0.5), 3))
        .collect()
}

/// Whether `path` sits in a git checkout: `.git` at it or above it (the Python knew only its own checkout).
fn in_checkout(path: &std::path::Path) -> Option<std::path::PathBuf> {
    path.ancestors()
        .find(|p| p.join(".git").exists())
        .map(std::path::Path::to_path_buf)
}

/// `Path.resolve()` (non-strict): the longest existing prefix resolved, the rest appended.
fn resolve(path: &std::path::Path) -> std::path::PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut existing = absolute.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return absolute,
        }
    }
}

/// `clip_root_problem(root)`.
fn clip_root_problem(root: &str) -> Option<String> {
    let resolved = resolve(std::path::Path::new(&crate::expanduser(root)));
    if in_checkout(&resolved).is_some() {
        return Some(format!(
            "{} is inside the checkout; frames never go in git",
            resolved.display()
        ));
    }
    let parent = resolved.parent().unwrap_or(&resolved);
    if !parent.is_dir() {
        return Some(format!(
            "{} does not exist (is the volume mounted?)",
            parent.display()
        ));
    }
    None
}

fn owner_only_dir(path: &str) -> Py<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(file_err(&e, path)),
    }
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| file_err(&e, path))?;
    if !handle
        .metadata()
        .map_err(|e| file_err(&e, path))?
        .file_type()
        .is_dir()
    {
        return Err(file_err(
            &std::io::Error::from_raw_os_error(libc::ENOTDIR),
            path,
        ));
    }
    handle
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|e| file_err(&e, path))
}

/// `Frigate.event_clip`: the recording into `target` (0600), refusing a body over `max_bytes` or one that is no mp4.
fn event_clip(frigate: &mut Frigate, event_id: &str, target: &str, max_bytes: i64) -> Py<i64> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(target)
        .map_err(|e| file_err(&e, target))?;
    let result: Py<i64> = (|| {
        let cap = usize::try_from(max_bytes.max(0))
            .unwrap_or(CLIP_BYTES_CEILING)
            .min(CLIP_BYTES_CEILING)
            .saturating_add(1);
        let url = format!("{}/api/events/{event_id}/clip.mp4", frigate.url);
        let body = frigate.open(&url, None, cap)?;
        if body.len() as i64 > max_bytes {
            return Err(PyErr::new(
                "ValueError",
                format!("clip is over the {max_bytes}-byte cap"),
            ));
        }
        if body.len() < 8 || &body[4..8] != b"ftyp" {
            return Err(PyErr::new(
                "ValueError",
                "the body is not an mp4 (no ftyp box)",
            ));
        }
        file.write_all(&body).map_err(|e| os_err(&e))?;
        Ok(body.len() as i64)
    })();
    if result.is_err() {
        let _partial_gone = std::fs::remove_file(target);
    }
    result
}

fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

/// What the clip verb was asked.
pub struct ClipAsk<'a> {
    pub count: i64,
    pub height: &'a str,
    pub timeout: f64,
    pub max_bytes: i64,
}

/// `clip_frames(event_id, env, root, ...)`: (receipt, exit code).
pub fn clip_frames(
    ctx: &mut Ctx,
    event_id: &str,
    env: &Env,
    root: &str,
    ask: &ClipAsk,
) -> Py<(Value, i32)> {
    let started = ctx.clock.monotonic();
    let mut receipt = py::dict(vec![
        ("ok", Value::Bool(false)),
        ("error", Value::Null),
        ("event_id", s(event_id)),
        ("dir", Value::Null),
        ("clip", Value::Null),
        ("frames", Value::List(Vec::new())),
        ("model", Value::Null),
        (
            "ms",
            py::dict(vec![
                ("fetch", int(0)),
                ("sample", int(0)),
                ("total", int(0)),
            ]),
        ),
    ]);
    let mut ms = [0i64; 2];
    let done = |ctx: &Ctx,
                receipt: &mut Value,
                ms: [i64; 2],
                error: Option<&str>,
                code: i32,
                message: Option<&str>| {
        py::set(receipt, "error", error.map_or(Value::Null, s));
        py::set(receipt, "ok", Value::Bool(error.is_none()));
        if let Some(m) = message.filter(|m| !m.is_empty()) {
            py::set(receipt, "message", s(&cut(m, 300)));
        }
        let shown = py::dict(vec![
            ("fetch", int(ms[0])),
            ("sample", int(ms[1])),
            ("total", int(ctx.ms_since(started))),
        ]);
        py::set(receipt, "ms", shown);
        Ok((receipt.clone(), code))
    };
    if event_id.is_empty() || !portable(event_id) {
        return done(
            ctx,
            &mut receipt,
            ms,
            Some("bad_event_id"),
            1,
            Some("the event id is not a portable name"),
        );
    }
    let root = crate::pure_path(&crate::expanduser(root));
    if let Some(problem) = clip_root_problem(&root) {
        return done(
            ctx,
            &mut receipt,
            ms,
            Some("clip_dir_unavailable"),
            2,
            Some(&problem),
        );
    }
    let folder = if root == "." {
        event_id.to_string()
    } else {
        crate::path_join(&root, event_id)
    };
    if let Err(e) = owner_only_dir(&root).and_then(|()| owner_only_dir(&folder)) {
        return done(
            ctx,
            &mut receipt,
            ms,
            Some("clip_dir_unavailable"),
            2,
            Some(&e.msg),
        );
    }
    py::set(&mut receipt, "dir", s(&folder));
    let clip = crate::path_join(&folder, "clip.mp4");
    let seq = CLIP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = crate::path_join(
        &folder,
        &format!(".clip.mp4.{}.{seq}.tmp", std::process::id()),
    );
    let mut frigate = Frigate::new(
        env.get_or("FRIGATE_URL", crate::DEFAULT_FRIGATE_URL),
        env.get("FRIGATE_USER"),
        env.get("FRIGATE_PASSWORD"),
        ask.timeout,
    );
    let fetched: Py<i64> = (|| {
        frigate.login()?;
        let size = event_clip(&mut frigate, event_id, &partial, ask.max_bytes)?;
        std::fs::rename(&partial, &clip).map_err(|e| file_err(&e, &partial))?;
        Ok(size)
    })();
    let size = match fetched {
        Ok(size) => size,
        Err(e) if caught(&e) => {
            best_effort::remove_file(&partial);
            ms[0] = ctx.ms_since(started);
            return done(ctx, &mut receipt, ms, Some("clip_failed"), 2, Some(&e.msg));
        }
        Err(e) => return Err(e),
    };
    ms[0] = ctx.ms_since(started);
    py::set(
        &mut receipt,
        "clip",
        py::dict(vec![("bytes", int(size)), ("duration_s", Value::Null)]),
    );
    let Some(ffmpeg) = proc::which("ffmpeg") else {
        return done(
            ctx,
            &mut receipt,
            ms,
            Some("ffmpeg_missing"),
            2,
            Some("no ffmpeg on PATH; the clip is kept, no frames sampled"),
        );
    };
    let sample_started = ctx.clock.monotonic();
    let mut frames: Vec<Value> = Vec::new();
    let ffmpeg_timeout = crate::clamp_timeout(ask.timeout, 10.0) * 3.0;
    let sampled: Py<()> = (|| {
        let probe = proc::run(
            &[
                ffmpeg.clone(),
                "-hide_banner".into(),
                "-i".into(),
                clip.clone(),
            ],
            ffmpeg_timeout,
            false,
        )?;
        let banner = String::from_utf8_lossy(&probe.stderr).into_owned();
        let duration = parse_duration(&banner);
        let mut clip_facts = py::dict(vec![("bytes", int(size)), ("duration_s", Value::Null)]);
        py::set(
            &mut clip_facts,
            "duration_s",
            duration.map_or(Value::Null, Value::Float),
        );
        py::set(&mut receipt, "clip", clip_facts);
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("frame-") && name.ends_with(".jpg") && name.len() >= 10 {
                    let path = entry.path();
                    std::fs::remove_file(&path)
                        .map_err(|e| file_err(&e, &path.to_string_lossy()))?;
                }
            }
        }
        for (index, at) in sample_times(duration.unwrap_or(0.0), ask.count)
            .into_iter()
            .enumerate()
        {
            let name = format!("frame-{:02}.jpg", index + 1);
            let target = crate::path_join(&folder, &name);
            let argv: Vec<String> = vec![
                ffmpeg.clone(),
                "-v".into(),
                "error".into(),
                "-ss".into(),
                format!("{at:.3}"),
                "-i".into(),
                clip.clone(),
                "-frames:v".into(),
                "1".into(),
                "-vf".into(),
                format!("scale=-2:{}", ask.height),
                "-q:v".into(),
                "3".into(),
                "-y".into(),
                target.clone(),
            ];
            proc::run(&argv, ffmpeg_timeout, true)?;
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&target)
            else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| file_err(&e, &target))?;
            let bytes = meta.len();
            frames.push(py::dict(vec![
                ("file", s(&name)),
                ("t_s", Value::Float(at)),
                ("bytes", int(bytes as i64)),
            ]));
        }
        Ok(())
    })();
    py::set(&mut receipt, "frames", Value::List(frames.clone()));
    ms[1] = ctx.ms_since(sample_started);
    match sampled {
        Ok(()) => {}
        Err(e) if tool_failed(&e) => {
            return done(
                ctx,
                &mut receipt,
                ms,
                Some("sample_failed"),
                2,
                Some(&e.msg),
            );
        }
        Err(e) => return Err(e),
    }
    if frames.is_empty() {
        return done(
            ctx,
            &mut receipt,
            ms,
            Some("sample_failed"),
            2,
            Some("ffmpeg wrote no frame"),
        );
    }
    done(ctx, &mut receipt, ms, None, 0, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_samples_match_the_python() {
        assert_eq!(
            parse_duration("  Duration: 01:02:03.5, start"),
            Some(3723.5)
        );
        assert_eq!(
            parse_duration("Duration: N/A, Duration: 00:00:10.00"),
            Some(10.0)
        );
        assert_eq!(parse_duration("Duration: 0:1:02"), None);
        assert_eq!(sample_times(10.0, 4), vec![1.25, 3.75, 6.25, 8.75]);
        assert_eq!(sample_times(0.0, 4), vec![0.0]);
        assert_eq!(sample_times(4.0, -3), vec![2.0]);
    }

    #[test]
    fn owner_only_dir_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!(
            "vulpine-vision-clip-hardening-{}",
            std::process::id()
        ));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real");
        std::fs::create_dir_all(&target).unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();
        assert!(owner_only_dir(&link.to_string_lossy()).is_err());
        let ok_dir = dir.join("fresh");
        assert!(owner_only_dir(&ok_dir.to_string_lossy()).is_ok());
        assert_eq!(
            std::fs::symlink_metadata(&ok_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        best_effort::remove_dir_all(&dir);
    }
}
