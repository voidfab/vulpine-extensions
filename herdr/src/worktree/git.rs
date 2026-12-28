use std::ffi::OsString;
use std::time::Duration;

use crate::courier::host;
use crate::pyjson;
use crate::standup::pyos;

const GIT: &str = "/usr/bin/git";
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn cps(s: &str) -> Vec<u32> {
    pyjson::str_of(s)
}

pub(crate) fn take(s: &[u32], n: usize) -> Vec<u32> {
    s.iter().copied().take(n).collect()
}

pub(crate) enum Fail {
    Runtime(Vec<u32>),
    Timeout(Vec<u32>),
    Crash(String),
}

pub(crate) struct GitOut {
    pub code: i32,
    pub stdout: Vec<u32>,
    pub stderr: Vec<u32>,
}

pub(crate) fn git(cwd: &[u32], args: &[&[u32]]) -> Result<GitOut, Fail> {
    let mut argv: Vec<Vec<u32>> = vec![
        cps(GIT),
        cps("--no-optional-locks"),
        cps("-C"),
        cwd.to_vec(),
    ];
    argv.extend(args.iter().map(|a| a.to_vec()));
    let os: Vec<OsString> = argv.iter().map(|a| host::to_os(a)).collect();
    let env = [("GIT_TERMINAL_PROMPT", "0"), ("LC_ALL", "C")];
    match host::run_capture(&os, &env, GIT_TIMEOUT) {
        host::Captured::Spawn(e) => Err(Fail::Crash(host::os_error_line(
            &e,
            os[0].as_os_str(),
            None,
        ))),
        host::Captured::Timeout => Err(Fail::Timeout(cps(&pyos::timeout_text(&argv, "30.0")))),
        host::Captured::Done {
            code,
            stdout,
            stderr,
        } => {
            let out = host::universal_newlines(&host::decode_strict(&stdout).map_err(Fail::Crash)?);
            let err = host::universal_newlines(&host::decode_strict(&stderr).map_err(Fail::Crash)?);
            Ok(GitOut {
                code,
                stdout: out,
                stderr: err,
            })
        }
    }
}

pub(crate) fn err_message(res: &GitOut, cmd: &[u32]) -> Vec<u32> {
    let text = if res.stderr.is_empty() {
        &res.stdout
    } else {
        &res.stderr
    };
    let stripped = pyjson::strip(text);
    if stripped.is_empty() {
        let mut msg = cps("git ");
        msg.extend_from_slice(cmd);
        msg.extend(cps(" failed"));
        msg
    } else {
        take(stripped, 300)
    }
}

pub(crate) fn out(cwd: &[u32], args: &[&[u32]]) -> Result<Vec<u32>, Fail> {
    let res = git(cwd, args)?;
    if res.code != 0 {
        return Err(Fail::Runtime(err_message(
            &res,
            args.first().copied().unwrap_or_default(),
        )));
    }
    Ok(res.stdout)
}

pub(crate) fn splitlines(s: &[u32]) -> Vec<&[u32]> {
    let breaks = |c: &u32| {
        matches!(
            *c,
            0x0A | 0x0B | 0x0C | 0x0D | 0x1C | 0x1D | 0x1E | 0x85 | 0x2028 | 0x2029
        )
    };
    let mut lines = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let start = i;
        while i < s.len() && !breaks(&s[i]) {
            i += 1;
        }
        lines.push(&s[start..i]);
        if i < s.len() {
            i += 1;
        }
    }
    lines
}

#[derive(Clone)]
pub(crate) struct WtEntry {
    pub path: Vec<u32>,
    pub branch: Option<Vec<u32>>,
    pub detached: bool,
}

pub(crate) fn parse_worktree_list(porcelain: &[u32]) -> Vec<WtEntry> {
    let mut rows = Vec::new();
    let mut cur: Option<WtEntry> = None;
    let wt_key = cps("worktree");
    let br_key = cps("branch");
    let det_key = cps("detached");
    let refs_heads = cps("refs/heads/");
    for line in splitlines(porcelain) {
        if pyjson::strip(line).is_empty() {
            if let Some(entry) = cur.take() {
                rows.push(entry);
            }
            continue;
        }
        let (key, value) = match line.iter().position(|&c| c == 0x20) {
            Some(pos) => (&line[..pos], &line[pos + 1..]),
            None => (line, &[][..]),
        };
        if key == wt_key.as_slice() {
            cur = Some(WtEntry {
                path: value.to_vec(),
                branch: None,
                detached: false,
            });
        } else if key == br_key.as_slice() {
            if let Some(entry) = cur.as_mut() {
                let b = value.strip_prefix(refs_heads.as_slice()).unwrap_or(value);
                entry.branch = Some(b.to_vec());
            }
        } else if key == det_key.as_slice() {
            if let Some(entry) = cur.as_mut() {
                entry.detached = true;
            }
        }
    }
    if let Some(entry) = cur {
        rows.push(entry);
    }
    rows
}

pub(crate) fn rstrip_slash(p: &[u32]) -> &[u32] {
    let end = p.iter().rposition(|&c| c != 0x2F).map_or(0, |k| k + 1);
    &p[..end]
}

/// `os.path.dirname` on POSIX.
pub(crate) fn dirname(p: &[u32]) -> Vec<u32> {
    let Some(pos) = p.iter().rposition(|&c| c == 0x2F) else {
        return Vec::new();
    };
    let head = &p[..pos + 1];
    if head.iter().all(|&c| c == 0x2F) {
        head.to_vec()
    } else {
        rstrip_slash(head).to_vec()
    }
}

pub(crate) fn basename(p: &[u32]) -> Vec<u32> {
    let pos = p.iter().rposition(|&c| c == 0x2F).map_or(0, |k| k + 1);
    p[pos..].to_vec()
}

pub(crate) fn workbench_dir(root: &[u32]) -> Vec<u32> {
    let mut out = rstrip_slash(root).to_vec();
    out.extend(cps("-workbenches"));
    out
}

pub(crate) fn worktree_path(root: &[u32], slug: &str) -> Vec<u32> {
    pyos::join(&workbench_dir(root), &cps(slug))
}

pub(crate) fn repo_folder(root: &[u32]) -> Result<Vec<u32>, Fail> {
    let trimmed = rstrip_slash(root);
    let dot_git = pyos::join(trimmed, &cps(".git"));
    if pyos::kind(&dot_git).1 {
        let res = git(
            trimmed,
            &[
                &cps("rev-parse"),
                &cps("--path-format=absolute"),
                &cps("--git-common-dir"),
            ],
        )?;
        let common = if res.code == 0 {
            rstrip_slash(pyjson::strip(&res.stdout)).to_vec()
        } else {
            Vec::new()
        };
        let suffix = cps("/.git");
        if common.ends_with(&suffix) {
            return Ok(basename(&dirname(&common)));
        }
    }
    Ok(basename(trimmed))
}

pub(crate) fn branch_prefix(root: &[u32]) -> Result<Vec<u32>, Fail> {
    let mut out = repo_folder(root)?;
    out.push(0x2F);
    Ok(out)
}

pub(crate) fn default_branch(root: &[u32]) -> Result<Vec<u32>, Fail> {
    match out(
        root,
        &[
            &cps("symbolic-ref"),
            &cps("--short"),
            &cps("refs/remotes/origin/HEAD"),
        ],
    ) {
        Ok(raw) => {
            let trimmed = pyjson::strip(&raw);
            let prefix = cps("origin/");
            let cand = trimmed.strip_prefix(prefix.as_slice()).unwrap_or(trimmed);
            // collect() keeps "master" when origin/HEAD names a ref it would not pass to git
            return Ok(if super::slug::valid_base(&pyjson::lossy(cand)) {
                cand.to_vec()
            } else {
                cps("master")
            });
        }
        Err(Fail::Runtime(_)) => {}
        Err(other) => return Err(other),
    }
    for cand in ["master", "main"] {
        let mut refname = cps("refs/heads/");
        refname.extend(cps(cand));
        let res = git(
            root,
            &[
                &cps("rev-parse"),
                &cps("--verify"),
                &cps("--quiet"),
                &refname,
            ],
        )?;
        if res.code == 0 {
            return Ok(cps(cand));
        }
    }
    Ok(cps("master"))
}

/// worktree.py `_parse_porcelain_v2(porcelain)`: the dirty and untracked counts and the paths they name, a rename by
/// its new path (its original follows as its own entry and is skipped); a short entry is counted and names nothing.
pub(crate) fn parse_porcelain_v2(porcelain: &[u32]) -> (usize, usize, Vec<Vec<u32>>) {
    let entries: Vec<&[u32]> = porcelain.split(|&c| c == 0).collect();
    let (mut dirty, mut untracked, mut paths) = (0, 0, Vec::new());
    let mut i = 0;
    while i < entries.len() {
        let e = entries[i];
        i += 1;
        let Some(&kind) = e.first() else {
            continue;
        };
        let field = |n: usize| e.splitn(n + 1, |&c| c == 0x20).nth(n).map(<[u32]>::to_vec);
        match kind {
            0x31 => {
                dirty += 1;
                paths.extend(field(8));
            }
            0x32 => {
                dirty += 1;
                paths.extend(field(9));
                i += 1;
            }
            0x75 => {
                dirty += 1;
                paths.extend(field(10));
            }
            0x3F => {
                untracked += 1;
                if e.len() > 2 {
                    paths.push(e[2..].to_vec());
                }
            }
            _ => {}
        }
    }
    (dirty, untracked, paths)
}
