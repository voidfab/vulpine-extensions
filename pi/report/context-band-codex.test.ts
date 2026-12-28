import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { contextAdvisory } from "./context-band.ts";
import { judgeStop, type StopDeps } from "./stop-hook.ts";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const WINDOW = 272_000;
const prompt = (text = "go on") => ({ type: "event_msg", payload: { type: "user_message", message: text } });
const userItem = (text: string) => ({ type: "response_item", payload: { type: "message", role: "user", content: [{ type: "input_text", text }] } });
/** A token_count event whose latest call held `pct` percent of the window. */
const counted = (pct: number, window: number | null = WINDOW) => {
  const total = Math.round((WINDOW * pct) / 100);
  return {
    type: "event_msg",
    payload: {
      type: "token_count",
      info: {
        total_token_usage: { input_tokens: total * 3, output_tokens: 900, total_tokens: total * 3 + 900 },
        last_token_usage: { input_tokens: total - 300, cached_input_tokens: total - 5000, output_tokens: 300, total_tokens: total },
        ...(window === null ? {} : { model_context_window: window }),
      },
    },
  };
};
const limitsOnly = () => ({ type: "event_msg", payload: { type: "token_count", info: null, rate_limits: { primary: { used_percent: 3 } } } });
const compacted = () => ({ type: "compacted", payload: { message: "", replacement_history: [] } });
const jsonl = (rows: unknown[]) => `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`;

describe("the codex band", () => {
  test("occupancy is the latest call's total_tokens of codex's own model_context_window", () => {
    const a = contextAdvisory(jsonl([prompt(), counted(30), counted(72), limitsOnly()]), {}, "codex");
    expect(a?.band).toBe(70);
    expect(a?.window).toBe(WINDOW);
    expect(a?.tokens).toBe(Math.round(WINDOW * 0.72));
    expect(a?.text).toContain("[vulpine-report context band 70%]");
  });

  test("the payload's window wins over the env; without either there is no band", () => {
    expect(contextAdvisory(jsonl([prompt(), counted(60)]), { VULPINE_CONTEXT_WINDOW_TOKENS: "1000000" }, "codex")?.window).toBe(WINDOW);
    expect(contextAdvisory(jsonl([prompt(), counted(60, null)]), { VULPINE_CONTEXT_WINDOW_TOKENS: String(WINDOW) }, "codex")?.band).toBe(55);
    expect(contextAdvisory(jsonl([prompt(), counted(90, null)]), {}, "codex")).toBeNull();
  });

  test("level-triggered: a band reached at an earlier turn-ending does not fire again; a compaction re-arms", () => {
    const earlier = [prompt(), counted(72), prompt("next"), counted(74)];
    expect(contextAdvisory(jsonl(earlier), {}, "codex")).toBeNull();
    expect(contextAdvisory(jsonl([...earlier, counted(86)]), {}, "codex")?.band).toBe(85);
    expect(contextAdvisory(jsonl([...earlier, compacted(), prompt("again"), counted(71)]), {}, "codex")?.band).toBe(70);
    const named = [prompt(), counted(56), userItem("Before you stop … [vulpine-report context band 55%] Context is about 56% full"), counted(58)];
    expect(contextAdvisory(jsonl(named), {}, "codex")).toBeNull();
  });

  test("the switch turns it off; a claude transcript read as codex is silent", () => {
    expect(contextAdvisory(jsonl([prompt(), counted(90)]), { VULPINE_CONTEXT_ADVISORY: "0" }, "codex")).toBeNull();
    const claude = { type: "assistant", message: { usage: { input_tokens: 10, cache_read_input_tokens: 190_000 } } };
    expect(contextAdvisory(jsonl([{ type: "user", message: { content: "x" } }, claude]), {}, "codex")).toBeNull();
  });
});

describe("judgeStop: a codex stage", () => {
  let ROOT = "";
  let HOME = "";
  let MISSION = "";
  const PANE = { HERDR_ENV: "1", HERDR_PANE_ID: "w5:p1" };
  let n = 0;

  beforeAll(() => {
    ROOT = fixtureDir("vulpine-context-band-codex");
    HOME = join(ROOT, "home");
    mkdirSync(join(HOME, "missions"), { recursive: true });
    MISSION = join(HOME, "missions", "build-4-jkl.md");
    writeFileSync(MISSION, "Objective: build it\n");
  });

  afterAll(() => {
    if (ROOT) removeFixture(ROOT);
  });

  function stage(pct: number): { file: string; deps: StopDeps; reports: string; state: string } {
    n += 1;
    const file = join(ROOT, `rollout-${n}.jsonl`);
    writeFileSync(file, jsonl([userItem(`Your mission is in the file ${MISSION} — read it in full before doing anything else`), prompt("mission"), counted(pct)]));
    const reports = join(ROOT, `reports-${n}`);
    const state = join(ROOT, `state-${n}`);
    return { file, reports, state, deps: { home: HOME, reportDir: reports, stateDir: state, roomFile: join(ROOT, "room.jsonl"), parentArgs: async () => [] } };
  }
  const stop = (file: string, extra: JsonRecord = {}) => JSON.stringify({ hook_event_name: "Stop", session_id: "s", turn_id: "t1", transcript_path: file, cwd: ROOT, stop_hook_active: false, ...extra });

  test("a block at 72 % carries the band inside its reason", async () => {
    const s = stage(72);
    const out = await judgeStop(stop(s.file), PANE, "codex", s.deps);
    expect(out.action).toBe("block");
    const reason = /* SAFETY: test fixture JSON matches target schema */ JSON.parse(out.stdout).reason as string;
    expect(reason).toContain("submit_task_report");
    expect(reason).toContain("[vulpine-report context band 70%]");
    expect(JSON.parse(readFileSync(join(s.state, "codex-stop-health.json"), "utf8")).context_band).toBe(70);
  });

  test("after the stage reported, a codex Stop prints nothing (codex's Stop has no additionalContext)", async () => {
    const s = stage(88);
    mkdirSync(s.reports, { recursive: true });
    writeFileSync(join(s.reports, "w5_p1.json"), JSON.stringify({ schema: "vulpine.agent-report/v1", pane_id: "w5:p1", mission_file: MISSION, at: new Date().toISOString(), seq: 1, status: "done" }));
    const out = await judgeStop(stop(s.file), PANE, "codex", s.deps);
    expect(out.action).toBe("allow");
    expect(out.stdout).toBe("");
  });

  test("never on the loop guard's continuation", async () => {
    const s = stage(90);
    const out = await judgeStop(stop(s.file, { stop_hook_active: true }), PANE, "codex", s.deps);
    expect(out.stdout).not.toContain("context band");
  });
});
