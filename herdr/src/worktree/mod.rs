pub(crate) mod args;
mod clone;
mod git;
pub(crate) mod slug;

use std::os::unix::ffi::OsStrExt;

use crate::courier::host;
use crate::pyjson::{self, Value};
use crate::scrub;
use crate::standup::{pyos, Obj};

use args::{parse_args, Args, Verb};
use clone::{clone_target, env_cps, ledger_append, ledger_path, lexists, now_iso, trust_mise};
use git::{
    basename, branch_prefix, cps, default_branch, out, parse_porcelain_v2, parse_worktree_list,
    splitlines, take, workbench_dir, worktree_path, Fail,
};
use slug::{is_sha, normalize_slug, parse_shortstat, valid_base, valid_repo};

struct Ctx {
    stderr: Vec<String>,
}

impl Ctx {
    fn new() -> Self {
        Self { stderr: Vec::new() }
    }
}

fn dot_git_exists(root: &[u32]) -> bool {
    let dot_git = pyos::join(root, &cps(".git"));
    let os = host::to_os(&dot_git);
    !os.as_bytes().contains(&0) && std::fs::metadata(&os).is_ok()
}

fn dot_git_is_dir(root: &[u32]) -> bool {
    pyos::kind(&pyos::join(root, &cps(".git"))).0
}

fn preflight(root_in: &[u32]) -> Result<Obj, String> {
    let mut info = Obj::default();
    // a root carrying a control or hidden character, or only spaces, names no checkout
    if root_in.iter().any(|&c| scrub::is_control_or_hidden(c)) || pyjson::strip(root_in).is_empty()
    {
        info.set("ok", Value::Bool(false));
        info.set("error", Value::str("not_a_checkout"));
        info.set("root", Value::str(""));
        info.set(
            "say",
            Value::str("there is no project checkout on that host"),
        );
        return Ok(info);
    }
    let root = pyos::realpath(root_in);
    if !dot_git_exists(&root) {
        let trimmed_end = root.iter().rposition(|&c| c != 0x2F).map_or(0, |k| k + 1);
        let base = basename(&root[..trimmed_end]);
        let folder = if base.is_empty() {
            "project".to_string()
        } else {
            pyjson::lossy(&base)
        };
        info.set("ok", Value::Bool(false));
        info.set("error", Value::str("not_a_checkout"));
        info.set("root", Value::Str(root));
        info.set(
            "say",
            Value::str(&format!("there is no {folder} checkout on that host")),
        );
        return Ok(info);
    }
    let primary = dot_git_is_dir(&root);
    info.set("ok", Value::Bool(true));
    info.set("root", Value::Str(root.clone()));
    info.set("primary_checkout", Value::Bool(primary));
    match preflight_git(&root, &mut info) {
        Ok(()) => Ok(info),
        Err(Fail::Crash(c)) => Err(c),
        Err(Fail::Runtime(msg) | Fail::Timeout(msg)) => {
            let mut fail = Obj::default();
            fail.set("ok", Value::Bool(false));
            fail.set("error", Value::str("git_failed"));
            fail.set("reason", Value::Str(take(&msg, 300)));
            fail.set("root", Value::Str(root));
            Ok(fail)
        }
    }
}

fn preflight_git(root: &[u32], info: &mut Obj) -> Result<(), Fail> {
    let br = out(
        root,
        &[&cps("rev-parse"), &cps("--abbrev-ref"), &cps("HEAD")],
    )?;
    info.set("branch", Value::Str(pyjson::strip(&br).to_vec()));
    let status = out(
        root,
        &[
            &cps("status"),
            &cps("--porcelain=v2"),
            &cps("-z"),
            &cps("--untracked-files=no"),
        ],
    )?;
    let (dirty, _, _) = parse_porcelain_v2(&status);
    info.set("dirty", Value::Int(dirty.to_string()));
    let porcelain = out(root, &[&cps("worktree"), &cps("list"), &cps("--porcelain")])?;
    let rows = parse_worktree_list(&porcelain);
    let bench = workbench_dir(root);
    let mut bench_prefix = bench.clone();
    bench_prefix.push(0x2F);
    let wts: Vec<Value> = rows
        .into_iter()
        .filter(|r| r.path.starts_with(&bench_prefix))
        .map(|r| {
            let mut row = Obj::default();
            row.set("name", Value::Str(basename(&r.path)));
            row.set("path", Value::Str(r.path));
            row.set(
                "branch",
                match r.branch {
                    Some(b) => Value::Str(b),
                    None => Value::Null,
                },
            );
            row.set("detached", Value::Bool(r.detached));
            row.into_value()
        })
        .collect();
    info.set("worktrees", Value::List(wts));
    info.set("workbench_dir", Value::Str(bench));
    let herdr_env = env_cps("HERDR_ENV") == Some(cps("1"));
    info.set("herdr_env", Value::Bool(herdr_env));
    let herdr_pane = match env_cps("HERDR_PANE_ID") {
        Some(p) => Value::Str(p),
        None => Value::Null,
    };
    info.set("herdr_pane", herdr_pane);
    Ok(())
}

fn find_existing<'a>(worktrees: &'a Value, target: &[u32]) -> Option<&'a Value> {
    let Value::List(items) = worktrees else {
        return None;
    };
    let target_real = pyos::realpath(target);
    items.iter().find(|w| match w.get("path") {
        Some(Value::Str(p)) => pyos::realpath(p) == target_real,
        _ => false,
    })
}

fn prepare(
    root_in: &[u32],
    name: &[u32],
    base: &[u32],
    repo: Option<&[u32]>,
    ctx: &mut Ctx,
) -> Result<Obj, Fail> {
    let info = preflight(root_in).map_err(Fail::Crash)?;
    if !info.get("ok").is_some_and(Value::truthy) {
        return Ok(info);
    }
    let Some(Value::Str(root)) = info.get("root").cloned() else {
        return Ok(info);
    };
    let Some(slug) = normalize_slug(name) else {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_name"));
        res.set("name", Value::Str(name.to_vec()));
        return Ok(res);
    };
    let base_s = pyjson::lossy(base);
    if !valid_base(&base_s) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_base"));
        res.set("base", Value::Str(base.to_vec()));
        return Ok(res);
    }
    let bench = workbench_dir(&root);
    if islink(&bench) {
        return Ok(refusal("workbench_is_symlink", "path", bench));
    }
    let path = worktree_path(&root, &slug);
    let parent = git::dirname(&path);
    if git::rstrip_slash(&pyos::realpath(&parent)) != git::rstrip_slash(&pyos::realpath(&bench))
        || parent != bench
    {
        return Ok(refusal("path_escape", "path", path));
    }
    let mut branch = branch_prefix(&root)?;
    branch.extend(cps(&slug));
    let mut ref_heads = cps("refs/heads/");
    ref_heads.extend(&branch);
    if branch.first() == Some(&0x2D)
        || branch.iter().any(|&c| scrub::is_control_or_hidden(c))
        || git::git(&root, &[&cps("check-ref-format"), &ref_heads])?.code != 0
    {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_branch"));
        res.set("branch", Value::Str(branch));
        return Ok(res);
    }
    let root_dirty = info.get("dirty").cloned().unwrap_or(Value::Int("0".into()));
    if let Some(existing) = info.get("worktrees").and_then(|w| find_existing(w, &path)) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(true));
        res.set("created", Value::Bool(false));
        res.set("root", Value::Str(root));
        res.set("name", Value::str(&slug));
        res.set("path", Value::Str(path));
        res.set(
            "branch",
            existing.get("branch").cloned().unwrap_or(Value::Null),
        );
        res.set("base", Value::Null);
        res.set("root_dirty", root_dirty);
        res.set(
            "say",
            Value::str(&format!(
                "the {} worktree already exists",
                slug.replace('-', " ")
            )),
        );
        return Ok(res);
    }
    if lexists(&path) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("path_taken"));
        res.set("path", Value::Str(path));
        return Ok(res);
    }
    let mut commit_spec = base.to_vec();
    commit_spec.extend(cps("^{commit}"));
    let resolved = git::git(
        &root,
        &[
            &cps("rev-parse"),
            &cps("--verify"),
            &cps("--quiet"),
            &commit_spec,
        ],
    )?;
    let mut base_sha = if resolved.code == 0 {
        pyjson::lossy(pyjson::strip(&resolved.stdout))
    } else {
        String::new()
    };
    if !is_sha(&base_sha) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_base"));
        res.set("base", Value::Str(base.to_vec()));
        return Ok(res);
    }
    if !lexists(&bench) {
        std::fs::create_dir_all(host::to_os(&bench))
            .map_err(|e| Fail::Crash(host::os_error_line(&e, &host::to_os(&bench), None)))?;
    } else if !pyos::kind(&bench).0 {
        // os.makedirs(exist_ok=True) raises FileExistsError when path exists and is not a dir
        let err = std::io::Error::from_raw_os_error(libc::EEXIST);
        return Err(Fail::Crash(host::os_error_line(
            &err,
            &host::to_os(&bench),
            None,
        )));
    }
    let branch_exists = git::git(
        &root,
        &[
            &cps("rev-parse"),
            &cps("--verify"),
            &cps("--quiet"),
            &ref_heads,
        ],
    )?
    .code
        == 0;
    let proc = if branch_exists {
        let p = git::git(
            &root,
            &[&cps("worktree"), &cps("add"), &cps("--"), &path, &branch],
        )?;
        let fork = git::git(&root, &[&cps("merge-base"), &cps(&base_sha), &ref_heads])?;
        if fork.code == 0 {
            let f = pyjson::lossy(pyjson::strip(&fork.stdout));
            if !f.is_empty() {
                base_sha = f;
            }
        }
        p
    } else {
        git::git(
            &root,
            &[
                &cps("worktree"),
                &cps("add"),
                &cps("-b"),
                &branch,
                &cps("--"),
                &path,
                &cps(&base_sha),
            ],
        )?
    };
    if proc.code != 0 {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("worktree_add_failed"));
        res.set(
            "reason",
            Value::Str(take(
                pyjson::strip(if proc.stderr.is_empty() {
                    &proc.stdout
                } else {
                    &proc.stderr
                }),
                300,
            )),
        );
        return Ok(res);
    }
    let mise_trusted = trust_mise(&path);
    let target_clone = clone_target(&root, &path).map_err(Fail::Crash)?;
    let tc_action = match target_clone.get("action") {
        Some(Value::Str(s)) => pyjson::lossy(s),
        _ => "None".to_string(),
    };
    let tc_reason = match target_clone.get("reason") {
        Some(Value::Str(s)) => pyjson::lossy(s),
        _ => "None".to_string(),
    };
    ctx.stderr.push(format!(
        "vulpine-herdr worktree: target clone {tc_action} ({tc_reason}) for {}",
        pyjson::lossy(&path)
    ));
    let head = pyjson::strip(&out(
        &path,
        &[&cps("rev-parse"), &cps("--short=9"), &cps("HEAD")],
    )?)
    .to_vec();
    let at = now_iso();
    let lp = ledger_path();
    let mut row = Obj::default();
    row.set("at", Value::str(&at));
    row.set("action", Value::str("prepare"));
    row.set("name", Value::str(&slug));
    row.set("path", Value::Str(path.clone()));
    row.set("branch", Value::Str(branch.clone()));
    row.set("base", Value::str(&base_sha));
    row.set("base_sha", Value::str(&base_sha));
    row.set("base_ref", Value::Str(base.to_vec()));
    row.set("branch_reused", Value::Bool(branch_exists));
    row.set("root", Value::Str(root.clone()));
    row.set("root_dirty", root_dirty.clone());
    row.set("target_clone", target_clone.clone());
    if let Some(r) = repo.filter(|r| !r.is_empty()) {
        row.set("repo", Value::Str(r.to_vec()));
    }
    let _ = ledger_append(&lp, &row.into_value());

    let mut res = Obj::default();
    res.set("ok", Value::Bool(true));
    res.set("created", Value::Bool(true));
    res.set("root", Value::Str(root));
    res.set("name", Value::str(&slug));
    res.set("path", Value::Str(path));
    res.set("branch", Value::Str(branch));
    res.set("mise_trusted", Value::Bool(mise_trusted));
    res.set("target_clone", target_clone);
    res.set("base", Value::str(&base_sha));
    res.set("base_ref", Value::Str(base.to_vec()));
    res.set("head_short", Value::Str(head));
    res.set("root_dirty", root_dirty);
    res.set(
        "say",
        Value::str(&format!(
            "a fresh worktree for {} on its own branch",
            slug.replace('-', " ")
        )),
    );
    if let Some(r) = repo.filter(|r| !r.is_empty()) {
        res.set("repo", Value::Str(r.to_vec()));
    }
    Ok(res)
}

fn list_worktrees(root_in: &[u32]) -> Result<Obj, Fail> {
    let info = preflight(root_in).map_err(Fail::Crash)?;
    if !info.get("ok").is_some_and(Value::truthy) {
        return Ok(info);
    }
    let mut rows = Vec::new();
    if let Some(Value::List(wts)) = info.get("worktrees") {
        for w in wts {
            let Some(Value::Str(wpath)) = w.get("path") else {
                continue;
            };
            let status = git::git(
                wpath,
                &[
                    &cps("status"),
                    &cps("--porcelain=v2"),
                    &cps("-z"),
                    &cps("--untracked-files=all"),
                ],
            )?;
            let (dirty, untracked, _) = if status.code == 0 {
                parse_porcelain_v2(&status.stdout)
            } else {
                (0, 0, Vec::new())
            };
            let mut row = Obj::default();
            if let Value::Dict(pairs) = w {
                for (k, v) in pairs {
                    row.set(&pyjson::lossy(k), v.clone());
                }
            }
            row.set("dirty_files", Value::Int(dirty.to_string()));
            row.set("untracked", Value::Int(untracked.to_string()));
            rows.push(row.into_value());
        }
    }
    let mut res = Obj::default();
    res.set("ok", Value::Bool(true));
    res.set("root", info.get("root").cloned().unwrap_or(Value::Null));
    res.set("worktrees", Value::List(rows));
    Ok(res)
}

fn remove(root_in: &[u32], name: &[u32], repo: Option<&[u32]>) -> Result<Obj, Fail> {
    let info = preflight(root_in).map_err(Fail::Crash)?;
    if !info.get("ok").is_some_and(Value::truthy) {
        return Ok(info);
    }
    let Some(slug) = normalize_slug(name) else {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_name"));
        res.set("name", Value::Str(name.to_vec()));
        return Ok(res);
    };
    let Some(Value::Str(root)) = info.get("root").cloned() else {
        return Ok(info);
    };
    let bench = workbench_dir(&root);
    if islink(&bench) {
        return Ok(refusal("workbench_is_symlink", "path", bench));
    }
    let path = worktree_path(&root, &slug);
    let existing = if islink(&path) {
        None
    } else {
        info.get("worktrees").and_then(|w| find_existing(w, &path))
    };
    let Some(existing) = existing else {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("no_such_worktree"));
        res.set("name", Value::str(&slug));
        return Ok(res);
    };
    let status = out(
        &path,
        &[
            &cps("status"),
            &cps("--porcelain=v2"),
            &cps("-z"),
            &cps("--untracked-files=all"),
        ],
    )?;
    if status.split(|&c| c == 0).any(|e| !e.is_empty()) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("worktree_dirty"));
        res.set("name", Value::str(&slug));
        res.set(
            "say",
            Value::str("that worktree still has uncommitted work; I left it alone"),
        );
        return Ok(res);
    }
    let proc = git::git(
        &root,
        &[&cps("worktree"), &cps("remove"), &cps("--"), &path],
    )?;
    if proc.code != 0 {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("worktree_remove_failed"));
        res.set(
            "reason",
            Value::Str(take(
                pyjson::strip(if proc.stderr.is_empty() {
                    &proc.stdout
                } else {
                    &proc.stderr
                }),
                300,
            )),
        );
        return Ok(res);
    }
    let branch = existing.get("branch").cloned().unwrap_or(Value::Null);
    let at = now_iso();
    let lp = ledger_path();
    let mut row = Obj::default();
    row.set("at", Value::str(&at));
    row.set("action", Value::str("remove"));
    row.set("name", Value::str(&slug));
    row.set("path", Value::Str(path.clone()));
    row.set("branch", branch.clone());
    row.set("root", Value::Str(root));
    if let Some(r) = repo.filter(|r| !r.is_empty()) {
        row.set("repo", Value::Str(r.to_vec()));
    }
    let _ = ledger_append(&lp, &row.into_value());

    let mut res = Obj::default();
    res.set("ok", Value::Bool(true));
    res.set("removed", Value::Bool(true));
    res.set("name", Value::str(&slug));
    res.set("path", Value::Str(path));
    res.set("branch", branch);
    res.set(
        "say",
        Value::str("the branch is kept; only the worktree directory is gone"),
    );
    Ok(res)
}

fn collect(root_in: &[u32], name: &[u32]) -> Result<Obj, Fail> {
    let info = preflight(root_in).map_err(Fail::Crash)?;
    if !info.get("ok").is_some_and(Value::truthy) {
        return Ok(info);
    }
    let Some(slug) = normalize_slug(name) else {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_name"));
        res.set("name", Value::Str(name.to_vec()));
        return Ok(res);
    };
    let Some(Value::Str(root)) = info.get("root").cloned() else {
        return Ok(info);
    };
    let path = worktree_path(&root, &slug);
    let Some(existing) = info.get("worktrees").and_then(|w| find_existing(w, &path)) else {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("no_such_worktree"));
        res.set("name", Value::str(&slug));
        return Ok(res);
    };
    let default = default_branch(&root)?;
    let mut range_two = cps("refs/heads/");
    range_two.extend(&default);
    range_two.extend(cps("..HEAD"));
    let mut range_three = cps("refs/heads/");
    range_three.extend(&default);
    range_three.extend(cps("...HEAD"));

    let log = out(
        &path,
        &[
            &cps("log"),
            &cps("--format=%s"),
            &cps("-n"),
            &cps("20"),
            &range_two,
        ],
    )?;
    let subjects: Vec<Vec<u32>> = splitlines(&log)
        .into_iter()
        .filter(|l| !pyjson::strip(l).is_empty())
        .map(|l| take(&scrub::sanitize(l), 300))
        .collect();
    let own_raw = out(&path, &[&cps("rev-list"), &cps("--count"), &range_two])?;
    let own: i64 = {
        let s = pyjson::strip(&own_raw);
        if s.is_empty() {
            0
        } else {
            pyjson::lossy(s).parse().unwrap_or(0)
        }
    };
    let stat = out(&path, &[&cps("diff"), &cps("--shortstat"), &range_three])?;
    let (files_changed, insertions, deletions) = parse_shortstat(&stat);
    let status = out(
        &path,
        &[
            &cps("status"),
            &cps("--porcelain=v2"),
            &cps("-z"),
            &cps("--untracked-files=all"),
        ],
    )?;
    let (dirty, untracked, changed_paths) = parse_porcelain_v2(&status);
    let diff_names = out(&path, &[&cps("diff"), &cps("--name-only"), &range_three])?;
    let mut paths: Vec<Vec<u32>> = Vec::new();
    for p in diff_names
        .split(|&c| c == 0x0A)
        .filter(|p| !p.is_empty())
        .map(<[u32]>::to_vec)
        .chain(changed_paths)
    {
        if !paths.contains(&p) {
            paths.push(p);
            if paths.len() == 40 {
                break;
            }
        }
    }
    let label = slug.replace('-', " ");
    let mut part0 = format!(
        "{label}: {own} own commit{}",
        if own != 1 { "s" } else { "" }
    );
    if !subjects.is_empty() {
        let first_three: Vec<String> = subjects.iter().take(3).map(|s| pyjson::lossy(s)).collect();
        part0.push_str(&format!(" ({})", first_three.join("; ")));
    }
    let part1 = format!("{files_changed} files, +{insertions}/-{deletions}");
    let part2 = if dirty == 0 && untracked == 0 {
        "clean".to_string()
    } else {
        format!("{} uncommitted", dirty + untracked)
    };
    let handoff_brief = format!("{part0}; {part1}; {part2}");
    let say = format!("collected {label}: {part1}; {part2}");

    let mut res = Obj::default();
    res.set("ok", Value::Bool(true));
    res.set("collected", Value::Bool(true));
    res.set("name", Value::str(&slug));
    res.set("path", Value::Str(path));
    res.set(
        "branch",
        existing.get("branch").cloned().unwrap_or(Value::Null),
    );
    res.set("default_branch", Value::Str(default));
    res.set("own_commits", Value::Int(own.to_string()));
    res.set(
        "subjects",
        Value::List(subjects.into_iter().take(10).map(Value::Str).collect()),
    );
    res.set("files_changed", Value::Int(files_changed.to_string()));
    res.set("insertions", Value::Int(insertions.to_string()));
    res.set("deletions", Value::Int(deletions.to_string()));
    res.set("dirty_files", Value::Int(dirty.to_string()));
    res.set("untracked", Value::Int(untracked.to_string()));
    res.set(
        "changed_paths",
        Value::List(paths.into_iter().map(Value::Str).collect()),
    );
    res.set("handoff_brief", Value::str(&handoff_brief));
    res.set("say", Value::str(&say));
    Ok(res)
}

/// `{"ok": False, "error": error, key: value}`.
fn refusal(error: &str, key: &str, value: Vec<u32>) -> Obj {
    let mut res = Obj::default();
    res.set("ok", Value::Bool(false));
    res.set("error", Value::str(error));
    res.set(key, Value::Str(value));
    res
}

/// `os.path.islink(path)`: false on any error.
fn islink(path: &[u32]) -> bool {
    let os = host::to_os(path);
    !os.as_bytes().contains(&0)
        && std::fs::symlink_metadata(&os).is_ok_and(|m| m.file_type().is_symlink())
}

fn name_required() -> Obj {
    let mut res = Obj::default();
    res.set("ok", Value::Bool(false));
    res.set("error", Value::str("name_required"));
    res
}

fn run(args: &Args, ctx: &mut Ctx) -> Result<Value, String> {
    if !valid_repo(args.repo.as_deref()) {
        let mut res = Obj::default();
        res.set("ok", Value::Bool(false));
        res.set("error", Value::str("bad_repo"));
        return Ok(res.into_value());
    }
    let root = cps(&args.root);
    let base = cps(&args.base);
    let name = args.name.as_deref().filter(|n| !n.is_empty()).map(cps);
    let repo = args.repo.as_deref().map(cps);
    let out = match args.verb {
        Verb::Preflight => preflight(&root).map_err(Fail::Crash),
        Verb::List => list_worktrees(&root),
        Verb::Prepare => match name {
            Some(n) => prepare(&root, &n, &base, repo.as_deref(), ctx),
            None => Ok(name_required()),
        },
        Verb::Collect => match name {
            Some(n) => collect(&root, &n),
            None => Ok(name_required()),
        },
        Verb::Remove => match name {
            Some(n) => remove(&root, &n, repo.as_deref()),
            None => Ok(name_required()),
        },
    };
    match out {
        Ok(obj) => Ok(obj.into_value()),
        Err(Fail::Runtime(msg) | Fail::Timeout(msg)) => {
            let mut fail = Obj::default();
            fail.set("ok", Value::Bool(false));
            fail.set("error", Value::str("git_failed"));
            fail.set("reason", Value::Str(take(&msg, 300)));
            Ok(fail.into_value())
        }
        Err(Fail::Crash(c)) => Err(c),
    }
}

pub fn main(args: &[String]) -> Result<(Option<String>, Option<String>, i32), crate::Usage> {
    let parsed = parse_args(args)?;
    let mut ctx = Ctx::new();
    match run(&parsed, &mut ctx) {
        Ok(val) => {
            let code = i32::from(!val.get("ok").is_some_and(Value::truthy));
            let err = if ctx.stderr.is_empty() {
                None
            } else {
                Some(ctx.stderr.join("\n"))
            };
            Ok((Some(pyjson::dumps(&val, true)), err, code))
        }
        Err(crash) => {
            ctx.stderr.push(crash);
            Ok((None, Some(ctx.stderr.join("\n")), 1))
        }
    }
}
