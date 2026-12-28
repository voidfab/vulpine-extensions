//! `frames`: the Admin app's picture path. Every mapped camera's latest frame, or one event's snapshot,
//! written as an owner-only JPEG (temp file + rename) into the folder the gateway names, with one receipt of names,
//! sizes and capture times and the hops' states. A Ring device's row is homectl's cached event frame.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vulpine_home::net::{file_err, PyErr};
use vulpine_home::py;
use vulpine_home::pyjson::{self, str_of, Value};

use crate::camera::{place_of, ring_frame, Env};
use crate::hops::{hop_row, vision_hop, Frigate};
use crate::text::{camera_number, fmt_g, place_words};
use crate::{caught, cut, field, s, vstr, Ctx, Py};
use vulpine_helper_support::best_effort;

const EVENT_FRAMES_KEPT: usize = 32;
pub const DEFAULT_FRAMES_MAX_WORKERS: usize = 4;
pub const MAX_FRAMES_WORKERS: usize = 16;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `FRAME_NAME.match(stem)`: `^[A-Za-z0-9][A-Za-z0-9._-]{0,90}$` (`$` also before a final newline).
pub fn portable(stem: &str) -> bool {
    let body = stem.strip_suffix('\n').unwrap_or(stem);
    let b = body.as_bytes();
    !b.is_empty()
        && b.len() <= 91
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// `frame_file_name(subject, event_id)`.
pub fn frame_file_name(subject: Option<&str>, event_id: Option<&str>) -> Option<String> {
    let event = event_id.filter(|e| !e.is_empty());
    let stem = match event {
        Some(id) => format!("event-{id}"),
        None => subject.unwrap_or("").to_string(),
    };
    if !portable(&stem) || stem.starts_with("event-") != event.is_some() {
        return None;
    }
    Some(format!("{stem}.jpg"))
}

/// `write_frame(out_dir, name, jpeg)`: owner-only and atomic.
pub fn write_frame(out_dir: &str, name: &str, jpeg: &[u8]) -> Py<()> {
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        if !std::path::Path::new(out_dir).is_dir() {
            return Err(file_err(&e, out_dir));
        }
    }
    let target = crate::path_join(out_dir, name);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = crate::path_join(
        out_dir,
        &format!(".{name}.{}.{seq}.tmp", std::process::id()),
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temp)
        .map_err(|e| file_err(&e, &temp))?;
    if let Err(e) = file.write_all(jpeg) {
        best_effort::remove_file(&temp);
        return Err(vulpine_home::net::os_err(&e));
    }
    drop(file);
    std::fs::rename(&temp, &target).map_err(|e| {
        best_effort::remove_file(&temp);
        let mut err = file_err(&e, &temp);
        err.msg = format!(
            "{} -> {}",
            err.msg,
            vulpine_home::pyjson::repr_str(&vulpine_home::pyjson::str_of(&target))
        );
        err
    })
}

/// `prune_event_frames(out_dir)`: keep the newest 32 `event-*.jpg`.
fn prune_event_frames(out_dir: &str) {
    let Ok(entries) = std::fs::read_dir(out_dir) else {
        return;
    };
    let mut files: Vec<(f64, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("event-") && name.ends_with(".jpg") && name.len() >= 10) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        files.push((mtime, path));
    }
    files.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    for (_, stale) in files.iter().skip(EVENT_FRAMES_KEPT) {
        best_effort::remove_file(stale);
    }
}

fn int(n: i64) -> Value {
    Value::Int(n.to_string())
}

fn now_ms(ctx: &Ctx) -> i64 {
    (ctx.clock.time() * 1000.0).trunc() as i64
}

/// `ring_frame_row(row, name, out_dir, ring_dir)`.
fn ring_frame_row(mut row: Value, name: &str, out_dir: &str, ring_dir: &str, now: f64) -> Value {
    let folder = crate::expanduser(ring_dir);
    let subject = vstr(&field(&row, "subject"));
    let Some(frame) = ring_frame(&folder, &subject, now) else {
        py::set(
            &mut row,
            "error",
            s("no_event_frame: Ring is snapshot only and no motion or doorbell snapshot is cached yet"),
        );
        return row;
    };
    let target = crate::path_join(out_dir, name);
    let copied: Py<()> = (|| {
        let same = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&target)
        {
            Ok(f) => {
                let is_match = f
                    .metadata()
                    .is_ok_and(|m| m.file_type().is_file() && m.len() == frame.jpeg.len() as u64);
                if is_match {
                    let mut existing = Vec::with_capacity(frame.jpeg.len());
                    f.take(frame.jpeg.len() as u64 + 1)
                        .read_to_end(&mut existing)
                        .map_err(|e| file_err(&e, &target))?;
                    existing == frame.jpeg
                } else {
                    false
                }
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR)
                ) =>
            {
                false
            }
            Err(e) => return Err(file_err(&e, &target)),
        };
        if !same {
            write_frame(out_dir, name, &frame.jpeg)?;
        }
        Ok(())
    })();
    if let Err(e) = copied {
        py::set(
            &mut row,
            "error",
            s(&format!("copy_failed: {}", cut(&e.msg, 200))),
        );
        return row;
    }
    py::set(&mut row, "file", s(name));
    py::set(&mut row, "bytes", int(frame.jpeg.len() as i64));
    py::set(
        &mut row,
        "captured_at_ms",
        int((frame.stamp * 1000.0).trunc() as i64),
    );
    py::set(&mut row, "event", s(&frame.event));
    row
}

/// What `frames` was asked: the folder, the frame height, the hop timeout, one event (id, subject), the Ring cache,
/// the one camera wanted when `--subject` came with no `--event`, `--subjects`, `--where`/`--place` filters,
/// and bounded worker concurrency.
#[derive(Clone)]
pub struct FramesAsk<'a> {
    pub out_dir: &'a str,
    pub height: &'a str,
    pub timeout: f64,
    pub event: Option<(&'a str, &'a str)>,
    pub ring_dir: &'a str,
    pub only: Option<&'a str>,
    /// `--subjects`, the cameras a camera event's run fetches, each as its thumbnail; `None`
    /// fetches every camera. Frigate is asked once per Frigate camera listed, a Ring device not at all.
    pub subjects: Option<Vec<String>>,
    pub where_query: Option<&'a str>,
    pub place: Option<&'a str>,
    pub max_workers: Option<i64>,
}

fn lower_field(row: &Value, key: &str) -> String {
    let val = field(row, key);
    if val.truthy() {
        py::lower(&vstr(&val))
    } else {
        String::new()
    }
}

fn place_words_val(val: &Value) -> String {
    if val.truthy() {
        place_words(&vstr(val))
    } else {
        String::new()
    }
}

fn match_camera_query(rows: &[Value], query: &str) -> Py<Vec<Value>> {
    let raw = py::lower(&py::strip(query));
    if raw.is_empty() {
        return Ok(rows.to_vec());
    }
    let exact_cam: Vec<Value> = rows
        .iter()
        .filter(|r| lower_field(r, "camera") == raw)
        .cloned()
        .collect();
    if !exact_cam.is_empty() {
        return Ok(exact_cam);
    }
    let exact_subj: Vec<Value> = rows
        .iter()
        .filter(|r| lower_field(r, "subject") == raw)
        .cloned()
        .collect();
    if !exact_subj.is_empty() {
        return Ok(exact_subj);
    }
    if let Some(num) = camera_number(Some(query))? {
        let target = Value::Int(num.to_string());
        return Ok(rows
            .iter()
            .filter(|r| field(r, "number") == target)
            .cloned()
            .collect());
    }
    let wanted = place_words(query);
    if wanted.is_empty() {
        return Ok(if rows.len() == 1 {
            rows.to_vec()
        } else {
            Vec::new()
        });
    }
    let exact_place: Vec<Value> = rows
        .iter()
        .filter(|row| {
            let candidates = [
                place_words_val(&field(row, "place")),
                place_words_val(&field(row, "room")),
                place_words_val(&place_of(row)),
            ];
            candidates.iter().any(|c| !c.is_empty() && *c == wanted)
        })
        .cloned()
        .collect();
    if !exact_place.is_empty() {
        return Ok(exact_place);
    }
    let partial: Vec<Value> = rows
        .iter()
        .filter(|row| {
            let names = [
                place_words_val(&field(row, "place")),
                place_words_val(&field(row, "room")),
                place_words_val(&place_of(row)),
                lower_field(row, "subject"),
                lower_field(row, "camera"),
            ];
            names
                .iter()
                .any(|name| !name.is_empty() && (name.contains(&wanted) || wanted.contains(name)))
        })
        .cloned()
        .collect();
    Ok(partial)
}

/// Filter mapped camera rows by `--where` and/or `--place` (case-insensitive exact/substring match).
pub fn filter_frame_rows(
    rows: &[Value],
    where_query: Option<&str>,
    place: Option<&str>,
) -> Py<Vec<Value>> {
    let mut matched = rows.to_vec();
    if let Some(w) = where_query.filter(|s| !s.trim().is_empty()) {
        matched = match_camera_query(&matched, w)?;
    }
    if let Some(p) = place.filter(|s| !s.trim().is_empty()) {
        matched = match_camera_query(&matched, p)?;
    }
    Ok(matched)
}

pub fn resolve_frames_workers(max_workers: Option<i64>, fixed_time: bool) -> Py<usize> {
    match max_workers.map(usize::try_from) {
        None => Ok(if fixed_time {
            1
        } else {
            DEFAULT_FRAMES_MAX_WORKERS
        }),
        Some(Ok(n)) if (1..=MAX_FRAMES_WORKERS).contains(&n) => Ok(n),
        Some(_) => Err(PyErr::new(
            "ValueError",
            format!("workers must be an integer between 1 and {MAX_FRAMES_WORKERS}"),
        )),
    }
}

struct FrigateJob {
    slot_idx: usize,
    camera: String,
    name: String,
    row: Value,
}

fn wall_now_ms(fixed_now_ms: Option<i64>) -> i64 {
    if let Some(ms) = fixed_now_ms {
        return ms;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| (d.as_secs_f64() * 1000.0).trunc() as i64)
}

/// Fetch Frigate snapshot jobs with bounded concurrency, per-call timeout isolation, and deterministic slot ordering.
fn run_frigate_jobs<F>(
    jobs: Vec<FrigateJob>,
    out_dir: &str,
    timeout: f64,
    effective_workers: usize,
    fixed_now_ms: Option<i64>,
    fetcher: F,
    ordered_slots: &mut [Option<Value>],
) -> Py<Option<PyErr>>
where
    F: Fn(&str) -> Py<Vec<u8>> + Send + Sync + 'static,
{
    let mut errors_by_slot: BTreeMap<usize, PyErr> = BTreeMap::new();
    let pool_size = effective_workers.min(jobs.len());
    if pool_size <= 1 {
        for mut job in jobs {
            match fetcher(&job.camera).and_then(|jpeg| {
                write_frame(out_dir, &job.name, &jpeg)?;
                Ok(jpeg.len())
            }) {
                Ok(size) => {
                    py::set(&mut job.row, "file", s(&job.name));
                    py::set(&mut job.row, "bytes", int(size as i64));
                    py::set(
                        &mut job.row,
                        "captured_at_ms",
                        int(wall_now_ms(fixed_now_ms)),
                    );
                }
                Err(e) if caught(&e) => {
                    py::set(
                        &mut job.row,
                        "error",
                        s(&format!("snapshot_failed: {}", cut(&e.msg, 200))),
                    );
                    errors_by_slot.insert(job.slot_idx, e);
                }
                Err(e) => return Err(e),
            }
            ordered_slots[job.slot_idx] = Some(job.row);
        }
        return Ok(errors_by_slot.into_values().next());
    }

    let total_jobs = jobs.len();
    let mut pending_rows: HashMap<usize, Value> = HashMap::with_capacity(total_jobs);
    for job in &jobs {
        pending_rows.insert(job.slot_idx, job.row.clone());
    }
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let cancelled = Arc::new(AtomicBool::new(false));
    let fetcher = Arc::new(fetcher);
    let out_dir_owned = Arc::new(out_dir.to_string());
    let (tx, rx) = mpsc::channel::<Result<(usize, Value, Option<PyErr>), PyErr>>();

    for _ in 0..pool_size {
        let queue = Arc::clone(&queue);
        let cancelled = Arc::clone(&cancelled);
        let fetcher = Arc::clone(&fetcher);
        let out_dir = Arc::clone(&out_dir_owned);
        let tx = tx.clone();
        std::thread::spawn(move || loop {
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            let next = queue.lock().ok().and_then(|mut q| q.pop_front());
            let Some(mut job) = next else {
                break;
            };
            let fetched = fetcher(&job.camera).and_then(|jpeg| {
                if cancelled.load(Ordering::Acquire) {
                    return Err(PyErr::new(
                        "TimeoutError",
                        format!("timed out after {}s", fmt_g(timeout)),
                    ));
                }
                write_frame(&out_dir, &job.name, &jpeg)?;
                Ok(jpeg.len())
            });
            let msg = match fetched {
                Ok(size) => {
                    py::set(&mut job.row, "file", s(&job.name));
                    py::set(&mut job.row, "bytes", int(size as i64));
                    py::set(
                        &mut job.row,
                        "captured_at_ms",
                        int(wall_now_ms(fixed_now_ms)),
                    );
                    Ok((job.slot_idx, job.row, None))
                }
                Err(e) if caught(&e) => {
                    py::set(
                        &mut job.row,
                        "error",
                        s(&format!("snapshot_failed: {}", cut(&e.msg, 200))),
                    );
                    Ok((job.slot_idx, job.row, Some(e)))
                }
                Err(e) => Err(e),
            };
            if tx.send(msg).is_err() {
                break;
            }
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.001));
    let mut completed = 0usize;
    while completed < total_jobs {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(Ok((slot_idx, row, err))) => {
                pending_rows.remove(&slot_idx);
                ordered_slots[slot_idx] = Some(row);
                if let Some(e) = err {
                    errors_by_slot.insert(slot_idx, e);
                }
                completed += 1;
            }
            Ok(Err(fatal)) => {
                cancelled.store(true, Ordering::Release);
                return Err(fatal);
            }
            Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
        }
    }
    if !pending_rows.is_empty() {
        cancelled.store(true, Ordering::Release);
        for (slot_idx, mut base_row) in pending_rows {
            let err = PyErr::new(
                "TimeoutError",
                format!("timed out after {}s", fmt_g(timeout)),
            );
            py::set(
                &mut base_row,
                "error",
                s(&format!("snapshot_failed: {}", err.msg)),
            );
            ordered_slots[slot_idx] = Some(base_row);
            errors_by_slot.insert(slot_idx, err);
        }
    }
    Ok(errors_by_slot.into_values().next())
}

/// Whether a run limited to `subjects` (or not limited) fetches `subject`.
pub fn listed(subject: &str, subjects: Option<&[String]>) -> bool {
    subjects.is_none_or(|list| list.iter().any(|one| one == subject))
}

/// The file stem of a camera's frame. `frames --subject <subject>` with no `--event` asks for
/// that one camera at the height given (the Admin's large picture) and writes it as `<subject>-large.jpg`, so it
/// never replaces the camera's thumbnail; every other run writes `<subject>.jpg`.
pub fn frame_stem(subject: &str, only: Option<&str>) -> String {
    match only {
        Some(_) => format!("{subject}-large"),
        None => subject.to_string(),
    }
}

/// Whether a run that wants `only` (one camera, or every camera) fetches `subject`.
pub fn wanted(subject: &str, only: Option<&str>) -> bool {
    only.is_none_or(|one| one == subject)
}

/// `frames(rows, env, out_dir, height, timeout, event, ring_dir)`.
pub fn frames(ctx: &mut Ctx, rows: &[Value], env: &Env, ask: &FramesAsk) -> Py<Value> {
    let FramesAsk {
        out_dir,
        height,
        timeout,
        event,
        ring_dir,
        only,
        ref subjects,
        where_query,
        place,
        max_workers,
    } = *ask;
    let subjects = subjects.as_deref();
    let started = ctx.clock.monotonic();
    let effective_workers = resolve_frames_workers(max_workers, ctx.fixed_time)?;
    let has_where_filter = where_query.is_some_and(|w| !w.trim().is_empty())
        || place.is_some_and(|p| !p.trim().is_empty());
    let selected_owned: Vec<Value>;
    let selected_rows: &[Value] = if event.is_none() && has_where_filter {
        selected_owned = filter_frame_rows(rows, where_query, place)?;
        if selected_owned.is_empty() {
            let asked = where_query
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .or_else(|| place.map(str::trim).filter(|p| !p.is_empty()))
                .unwrap_or("");
            return Ok(py::dict(vec![
                ("ok", Value::Bool(false)),
                ("error", s("unknown_camera")),
                (
                    "message",
                    s(&format!(
                        "no camera matches {}",
                        pyjson::repr_str(&str_of(asked))
                    )),
                ),
                ("frames", Value::List(Vec::new())),
                ("cameras", Value::List(rows.to_vec())),
                ("hops", Value::List(Vec::new())),
                ("ms", int(ctx.ms_since(started))),
            ]));
        }
        &selected_owned
    } else {
        rows
    };

    let frigate_url = env
        .get_or("FRIGATE_URL", crate::DEFAULT_FRIGATE_URL)
        .to_string();
    let mut frigate = Frigate::new(
        &frigate_url,
        env.get("FRIGATE_USER"),
        env.get("FRIGATE_PASSWORD"),
        timeout,
    );
    let filtered = event.is_some() || subjects.is_some() || has_where_filter;
    let hops = |error: Option<&PyErr>| -> Py<Value> {
        let mut out = vec![hop_row("frigate", &frigate_url, error)?];
        // A run for some cameras (a camera event's or --where/--place) skips the probe.
        if !filtered {
            if let Some(vision) = vision_hop(env.get("VISION_URL"))? {
                out.push(vision);
            }
        }
        Ok(Value::List(out))
    };
    // A run for Ring devices only asks Frigate nothing, not even its login (about 0.2 s on the gateway host).
    let asks_frigate = if event.is_some() {
        true
    } else if subjects.is_some() || has_where_filter {
        selected_rows.iter().any(|row| {
            let subject_text = vstr(&field(row, "subject"));
            field(row, "camera").truthy()
                && wanted(&subject_text, only)
                && listed(&subject_text, subjects)
                && field(row, "source") != s("ring")
        })
    } else {
        true
    };
    let logged_in = if asks_frigate {
        frigate.login()
    } else {
        Ok(())
    };
    if let Err(e) = logged_in {
        if !caught(&e) {
            return Err(e);
        }
        let hops = hops(Some(&e))?;
        return Ok(py::dict(vec![
            ("ok", Value::Bool(false)),
            ("error", s(&format!("login_failed: {}", cut(&e.msg, 200)))),
            ("frames", Value::List(Vec::new())),
            ("hops", hops),
            ("ms", int(ctx.ms_since(started))),
        ]));
    }
    let mut results: Vec<Value> = Vec::new();
    let mut first_error: Option<PyErr> = None;
    if let Some((event_id, subject)) = event {
        let mut row = py::dict(vec![
            ("subject", s(subject)),
            ("place", Value::Null),
            ("file", Value::Null),
            ("bytes", int(0)),
            ("captured_at_ms", int(0)),
            ("error", Value::Null),
        ]);
        match frame_file_name(None, Some(event_id)) {
            None => py::set(&mut row, "error", s("event id is not a portable name")),
            Some(name) => {
                let fetched: Py<usize> = (|| {
                    let mut jpeg = frigate.event_snapshot(event_id, height)?;
                    if jpeg.len() > crate::EVENT_FRAME_MAX_BYTES {
                        match frigate.event_thumbnail(event_id) {
                            Ok(small) if !small.is_empty() => jpeg = small,
                            Ok(_) => {}
                            Err(e) if caught(&e) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    write_frame(out_dir, &name, &jpeg)?;
                    Ok(jpeg.len())
                })();
                match fetched {
                    Ok(size) => {
                        py::set(&mut row, "file", s(&name));
                        py::set(&mut row, "bytes", int(size as i64));
                        py::set(&mut row, "captured_at_ms", int(now_ms(ctx)));
                        prune_event_frames(out_dir);
                    }
                    Err(e) if caught(&e) => {
                        py::set(
                            &mut row,
                            "error",
                            s(&format!("snapshot_failed: {}", cut(&e.msg, 200))),
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        results.push(row);
    } else {
        let mut ordered_slots: Vec<Option<Value>> = Vec::new();
        let mut frigate_jobs: Vec<FrigateJob> = Vec::new();
        for camera_row in selected_rows {
            let camera = field(camera_row, "camera");
            let subject = field(camera_row, "subject");
            if !camera.truthy() || !subject.truthy() {
                continue;
            }
            let subject_text = vstr(&subject);
            if !wanted(&subject_text, only) || !listed(&subject_text, subjects) {
                continue;
            }
            let source = field(camera_row, "source");
            let is_ring = source == s("ring");
            let mut row = py::dict(vec![
                ("subject", subject.clone()),
                ("place", place_of(camera_row)),
                ("number", field(camera_row, "number")),
                (
                    "source",
                    if source.truthy() {
                        source.clone()
                    } else {
                        s("frigate")
                    },
                ),
                ("live", Value::Bool(!is_ring)),
                ("file", Value::Null),
                ("bytes", int(0)),
                ("captured_at_ms", int(0)),
                ("error", Value::Null),
            ]);
            let Some(name) = frame_file_name(Some(&frame_stem(&subject_text, only)), None) else {
                py::set(&mut row, "error", s("subject is not a portable name"));
                ordered_slots.push(Some(row));
                continue;
            };
            if is_ring {
                let now = ctx.clock.time();
                ordered_slots.push(Some(ring_frame_row(row, &name, out_dir, ring_dir, now)));
                continue;
            }
            let slot_idx = ordered_slots.len();
            ordered_slots.push(None);
            frigate_jobs.push(FrigateJob {
                slot_idx,
                camera: vstr(&camera),
                name,
                row,
            });
        }
        if !frigate_jobs.is_empty() {
            let height_owned = height.to_string();
            let fixed_now = ctx.fixed_time.then(|| now_ms(ctx));
            let base_frigate = frigate.clone();
            first_error = run_frigate_jobs(
                frigate_jobs,
                out_dir,
                timeout,
                effective_workers,
                fixed_now,
                move |camera| {
                    let mut client = base_frigate.clone();
                    client.snapshot(camera, &height_owned)
                },
                &mut ordered_slots,
            )?;
        }
        results = ordered_slots.into_iter().flatten().collect();
    }
    let written = results.iter().any(|r| field(r, "file").truthy());
    let frigate_answered = results
        .iter()
        .any(|r| field(r, "source") != s("ring") && field(r, "file").truthy());
    let hop_error = if frigate_answered || results.is_empty() {
        None
    } else {
        first_error.as_ref()
    };
    let hops = hops(hop_error)?;
    Ok(py::dict(vec![
        ("ok", Value::Bool(written)),
        (
            "error",
            if written {
                Value::Null
            } else {
                s("no_frame_written")
            },
        ),
        ("frames", Value::List(results)),
        ("hops", hops),
        ("ms", int(ctx.ms_since(started))),
    ]))
}

#[cfg(test)]
mod tests {
    /// `frames --subject <subject>` with no event is that one camera, written beside its thumbnail under its
    /// own name; a run for every camera keeps each camera's own file.
    #[test]
    fn one_cameras_large_frame_has_its_own_name_and_asks_no_other_camera() {
        assert_eq!(
            super::frame_stem("camera-4", Some("camera-4")),
            "camera-4-large"
        );
        assert_eq!(super::frame_stem("camera-4", None), "camera-4");
        assert!(super::wanted("camera-4", Some("camera-4")));
        assert!(!super::wanted("camera-1", Some("camera-4")));
        assert!(super::wanted("camera-1", None));
        assert_eq!(
            super::frame_file_name(
                Some(&super::frame_stem("front-door", Some("front-door"))),
                None
            )
            .as_deref(),
            Some("front-door-large.jpg")
        );
    }

    use super::*;

    /// A run limited to some cameras fetches those and no other; an unlimited run fetches all.
    #[test]
    fn a_listed_run_fetches_its_cameras_only() {
        let list = vec!["camera-2".to_string(), "front-door".to_string()];
        assert!(listed("camera-2", Some(&list)));
        assert!(!listed("camera-1", Some(&list)));
        assert!(!listed("camera-1", Some(&[])));
        assert!(listed("camera-1", None));
    }

    #[test]
    fn names_are_bare_and_portable() {
        assert_eq!(
            frame_file_name(Some("camera-1"), None).as_deref(),
            Some("camera-1.jpg")
        );
        assert_eq!(
            frame_file_name(None, Some("1.5-x")).as_deref(),
            Some("event-1.5-x.jpg")
        );
        assert_eq!(frame_file_name(Some("../up"), None), None);
        assert_eq!(frame_file_name(Some("event-x"), None), None);
        assert!(portable("a\n") && !portable("") && !portable("-a"));
    }

    #[test]
    fn write_frame_is_0600_and_prune_does_not_follow_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "vulpine-vision-frames-hardening-{}",
            std::process::id()
        ));
        best_effort::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.to_string_lossy().into_owned();
        write_frame(&out, "cam-1.jpg", b"\xff\xd8\xff\xe0abc").unwrap();
        let meta = std::fs::symlink_metadata(dir.join("cam-1.jpg")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        // Symlink named event-*.jpg must not be counted or removed as a regular event frame.
        let outside = dir.join("outside.jpg");
        std::fs::write(&outside, b"keep").unwrap();
        symlink(&outside, dir.join("event-000.jpg")).unwrap();
        for i in 1..=(EVENT_FRAMES_KEPT + 2) {
            write_frame(&out, &format!("event-{i:03}.jpg"), b"\xff\xd8\xff").unwrap();
        }
        prune_event_frames(&out);
        assert!(dir
            .join("event-000.jpg")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        best_effort::remove_dir_all(&dir);
    }
}
