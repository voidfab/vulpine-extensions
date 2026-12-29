# Pi extensions

Three extensions for the [Pi](https://pi.dev) coding agent, from the Vulpine voice assistant. None of them needs
Vulpine.

| Extension | What it adds | Where it loads |
| --- | --- | --- |
| `todo-list` | A `todo_list` tool and a `/todos` command. The list is a file, so it outlives the session | A herdr pane, or any Pi with `VULPINE_TODO_LIST=1` |
| `batch-order` | Tool calls sent in one message wait for the earlier calls they conflict with | A herdr pane |
| `report` | A `submit_task_report` tool that writes a checked JSON report of the work | A herdr pane |

A herdr pane means `HERDR_ENV=1` and a `HERDR_PANE_ID` such as `w1:p3`; [herdr](https://herdr.dev), the terminal
multiplexer for agents, sets both. Anywhere else an extension registers nothing, so without herdr only `todo-list` does anything, and only once you
set `VULPINE_TODO_LIST=1`.

## Install

    pi install git:github.com/voidfab/vulpine-extensions

This installs all three. To try one from a clone without installing it:

    bun install    # at the repository's root
    VULPINE_TODO_LIST=1 pi -e ./pi/todo-list/index.ts

### Turn one off

Run `pi config` and clear the extension's box. There is no environment variable that turns one off, and in a herdr pane
all three load. In a pane, each does this:

- `todo-list` adds a tool and a command, and writes a file when the agent uses the tool.
- `batch-order` replaces Pi's `read`, `write`, `edit` and `bash` with versions that wait their turn. They keep your
  `shellPath`, `shellCommandPrefix` and `images.autoResize` settings.
- `report` adds a tool, writes reports, and extends Pi's `PATH`.

Written against Pi 1.4.0 and Effect 4.2.0, on macOS.

## todo-list

There is one list per working directory, a private (0600) JSON file under `~/.local/state/vulpine/todo-list/`.
`VULPINE_TODO_LIST_FILE` names another file. A new Pi session in the same directory opens the same list.

- An item is `pending`, `in_progress` or `completed`, and can have a parent. The tool adds, updates, moves, starts,
  pauses, completes, reopens and removes items, alone or as one batch.
- `/todos` shows the open items without a model call; `/todos all` includes the completed ones.
- Two agents on one list take turns through a lock file, so neither loses the other's change.
- A list that cannot be read is moved aside, and the agent is told.

## batch-order

Pi runs the tool calls of one assistant message at the same time. If a message holds an `edit` and a `bash` that runs the
tests, the tests can start first. This extension wraps `read`, `write`, `edit` and `bash`, so a call waits for an
earlier call it conflicts with, such as a write to the same file. Calls that do not conflict still run together.

To try it outside herdr:

    HERDR_ENV=1 HERDR_PANE_ID=w1:p1 pi -e ./pi/batch-order/index.ts

## report

The agent calls `submit_task_report` when it is finished, blocked or stopping short. A report has a status (`done`,
`blocked` or `incomplete`), a short summary and evidence. The extension adds what it saw for itself: the files edited,
the checks that ran and how they ended, the git HEAD, and the token use. A malformed report is refused with the reason.

A pane can be started on a mission, a prompt that begins `Your mission is in the file /path/to/mission.md`, or with
`VULPINE_STAGE_MISSION` set to that path. Such a pane reminds itself to report if its turn ends without one.

It writes under `~/.local/state/vulpine/`:

- `agent-reports/`: the reports, one private file for a pane's latest and a history (`VULPINE_AGENT_REPORT_DIR` moves it);
- `herdr-room.jsonl`: one line for each report (`VULPINE_ROOM_FILE` moves it).

It also appends the usual developer folders that exist (Homebrew, `~/.local/bin`, Nix and the system's) to Pi's own
`PATH`, because a pane started by a service often lacks them.

### Claude Code, Codex and OpenCode

The same report is available to other agents in a herdr pane, as a one-tool MCP server and a Stop hook. Build both as
single files for Node:

    bun run build:report-mcp     # dist/report-mcp.mjs
    bun run build:report-stop    # dist/report-stop.mjs

    node dist/report-mcp.mjs --kind claude      # or codex, opencode; MCP over stdio
    node dist/report-stop.mjs --agent claude    # or codex; reads the hook's JSON on stdin

The Stop hook asks for a report only in a pane that was started on a mission: at most twice by default, then it writes a
fallback report itself. Every run, in a pane or not, also rewrites
`~/.local/state/vulpine/report-carrier/<agent>-stop-health.json` with the time, what the hook did and the pane's id, so
you can see that the hook is installed and running. Nothing from the conversation goes into that file. `pi/report/session_mcp_config.ts` builds the MCP configuration for one
session of each agent.

The hook also gives one line of advice when the context first passes 55, 70 and 85 percent of its window.
`VULPINE_CONTEXT_ADVISORY=0` turns that off, and `VULPINE_CONTEXT_WINDOW_TOKENS` sets the window.

## Tests

    bun install
    bun run typecheck
    bun test

`pi/testkit/` holds the test helpers. A test may start only a fake inside its own temporary folder, or the real `bun`,
`node`, `python3` or `git`.

## Credits

- `pi/todo-list` is [@fitchmultz/pi-todo-list](https://github.com/fitchmultz/pi-todo-list) 0.6.1 (MIT), changed
  to keep the list in a file. Its license is `pi/todo-list/LICENSE`.
- The ordering rules in `pi/batch-order` are ported from pi-batch-order (MIT). Its license is
  `pi/batch-order/LICENSE-pi-batch-order`.
- The check classifier in `pi/report` (`index.ts`, `verified_done.ts`) is ported from pi-warden (MIT). Its license is
  `pi/report/LICENSE-pi-warden`.
- The context advice in `pi/report/context-band.ts` is ported from opinionate's Stop hook (MIT). Its license is
  `pi/report/LICENSE-opinionate`.
