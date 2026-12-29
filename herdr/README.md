# vulpine-herdr

One command-line program with small helpers for people who run coding agents in terminal panes and git worktrees.
Most commands print one JSON object, so a script or another agent can read the answer.

| Command | What it answers or does | Needs `herdr` |
| --- | --- | --- |
| `convo latest` | The last thing a Claude Code, pi or Codex agent said, read from its own session file | no |
| `checks digest` | Did the tests pass, from the check output copied off a terminal | no |
| `standup` | What landed, what is unmerged and what is uncommitted, per worktree | optional |
| `verify` | Do the claims in an agent's task report match the worktree's real git state | no |
| `worktree` | Preflight, prepare, list, remove and collect one worktree per task | no |
| `pane run` | Run one bounded command in one exact herdr pane | yes |
| `courier deliver` | Hand the notes held for a busy pane to its agent | yes, or `hc` for a pane that is an `hc` terminal |

The `herdr` crate is also a small library: `vulpine_herdr::retry_backoff` decides whether and when to retry an agent
that stopped on a rate limit, an overload, a server error or a timeout.

## What it needs

- macOS or Linux, and git at `/usr/bin/git`
- Rust 1.91 or later to build
- [`herdr`](https://github.com/herdrdev/herdr), a terminal multiplexer for coding agents, for the commands marked above
- `hc`, the command of [herdr-core](https://github.com/herdrdev/herdr-core), only to deliver notes to a terminal it runs
  (an address such as `t7`)
- [`ripwire`](https://github.com/redhat-et/ripwire), a code analysis tool, is optional. When it is there, `verify` runs it
  on the worktree and adds two informational rows. It takes the first `ripwire` in `~/.local/bin`, `/opt/homebrew/bin`,
  `/usr/local/bin` or on the `PATH`; `VULPINE_DISPATCH_RIPWIRE=off` stops that

Build it from the repository's root ([README](../README.md)); the program is `target/release/vulpine-herdr`.

## Try it

```sh
# The last message in one Claude Code session file
vulpine-herdr convo latest --agent claude --session-path ~/.claude/projects/my-project/session.jsonl

# A pass or fail reading of saved test output
cargo test 2>&1 | tail -80 > screen.txt
vulpine-herdr checks digest --file screen.txt

# What happened in this checkout and its worktrees in the last day
vulpine-herdr standup --root "$PWD" --since 24h

# A worktree for one task, then remove it
vulpine-herdr worktree prepare --root "$PWD" --name fix-login
vulpine-herdr worktree list --root "$PWD"
vulpine-herdr worktree remove --root "$PWD" --name fix-login
```

`worktree prepare` puts the worktree in a folder beside the checkout, named `<checkout>-workbenches`, on a branch named
`<checkout>/<task>`. On macOS it also makes a copy-on-write clone of the checkout's `target` folder, so the first build
in the worktree is not cold. If the checkout has a `mise.toml` and mise is installed, it runs `mise trust` on the new
worktree. `worktree remove` refuses a worktree that has uncommitted or untracked files.

## Task reports

`verify --report report.json` reads a JSON object whose `schema` is `vulpine.agent-report/v1`:

```json
{
  "schema": "vulpine.agent-report/v1",
  "cwd": "/path/to/worktree",
  "status": "done",
  "head_sha": "<commit the agent says it left>",
  "evidence": [
    {"kind": "changed-files", "text": "src/login.rs, tests/login.rs"},
    {"kind": "tests-run", "text": "cargo test --test login"}
  ]
}
```

It compares the named paths and commits with git and never runs a command the report names. A claim of passing tests
with no recorded run stays unverified.

## Held notes

`courier deliver --pane w1:p2` reads a JSON-lines file and sends each note held for that pane. A note is a row with
`"kind": "operator_note"`, a `text`, and the pane's id in the `held_for` list. An optional `group` limits the note to
agents whose folder has that name. Text is cleaned of control characters and escape sequences before it is sent.
Notes go to the agent as text it will read, so only trusted people and programs should be able to write that file.

## Settings

| Variable | Meaning |
| --- | --- |
| `VULPINE_ROOM_FILE` | The held notes; `~/.local/state/vulpine/herdr-room.jsonl` when unset |
| `VULPINE_ROOM_COURIER_STATE` | The courier's ledger of what it sent |
| `VULPINE_HANDOFFS_LEDGER` | The log `worktree prepare` and `remove` append to |
| `VULPINE_WORKTREE_TARGET_CLONE` | `0` turns the `target` clone off |
| `VULPINE_TARGET_CLONE_MIN_FREE_MB` | Free disk space the clone must leave alone |
| `VULPINE_WORKTREE_MISE` | A path to mise, or `off` |
| `VULPINE_DISPATCH_RIPWIRE` | `off` skips ripwire in `verify` |

## Limits

- `checks digest` reads text on a screen. It is a hint, not proof that the tests ran.
- `convo latest` depends on the session file formats of Claude Code, pi and Codex, which can change.
- `standup` also reads work items from a `.memento` folder if the checkout has one.
- The commands were ported from Python scripts, so some messages and number formats look like Python's. Comments that
  name a `.py` file refer to those scripts, which are not in this repository.
