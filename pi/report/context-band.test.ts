import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { ADVISORY_SWITCH, advisoryOutput, advisoryText, bandOf, CONTEXT_BANDS, contextAdvisory, DEFAULT_WINDOW_TOKENS, HOOK_OUTPUT_CAP_CHARS, LARGE_WINDOW_TOKENS, usageTokens, windowFor } from "./context-band.ts";
import { blockOutput, judgeStop, type StopDeps } from "./stop-hook.ts";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const W = DEFAULT_WINDOW_TOKENS;
const prompt = (text = "go on") => ({ type: "user", message: { role: "user", content: text } });
const toolResult = () => ({ type: "user", message: { role: "user", content: [{ type: "tool_result", tool_use_id: "t", content: "ok" }] } });
/** An assistant row whose context is `pct` percent of the 200k window (split across the three input fields). */
const said = (pct: number, extra: JsonRecord = {}) => {
  const total = Math.round((W * pct) / 100);
  return { type: "assistant", message: { model: "claude-test", content: [{ type: "text", text: "working" }], usage: { input_tokens: 10, cache_creation_input_tokens: 1000, cache_read_input_tokens: total - 1010, output_tokens: 50 } }, ...extra };
};
const boundary = () => ({ type: "system", subtype: "compact_boundary", content: "Conversation compacted" });
const jsonl = (rows: unknown[]) => `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`;

describe("occupancy", () => {
  test("is input + cache-creation + cache-read of one message, never a sum across messages", () => {
    expect(usageTokens({ input_tokens: 5, cache_creation_input_tokens: 7, cache_read_input_tokens: 11, output_tokens: 999 })).toBe(23);
    expect(usageTokens(null)).toBe(0);
    expect(contextAdvisory(jsonl([prompt(), said(40), said(40)]), {})).toBeNull();
  });

  test("bands are the highest threshold at or under the percent", () => {
    expect(CONTEXT_BANDS).toEqual([55, 70, 85]);
    expect([54.9, 55, 69.9, 70, 84.9, 85, 130].map(bandOf)).toEqual([0, 55, 55, 70, 70, 85, 85]);
  });

  test("the window: the switch, else 1M once a turn is past 200k, else 200k", () => {
    expect(windowFor(150_000, {})).toBe(W);
    expect(windowFor(250_000, {})).toBe(LARGE_WINDOW_TOKENS);
    expect(windowFor(150_000, { VULPINE_CONTEXT_WINDOW_TOKENS: "1000000" })).toBe(1_000_000);
    expect(windowFor(150_000, { VULPINE_CONTEXT_WINDOW_TOKENS: "nonsense" })).toBe(W);
  });
});

describe("the advisory is level-triggered", () => {
  test("a turn crossing 70 % with no earlier band gets one advisory naming the band", () => {
    const a = contextAdvisory(jsonl([prompt(), said(30), toolResult(), said(72)]), {});
    expect(a?.band).toBe(70);
    expect(a?.text).toContain("[vulpine-report context band 70%]");
    expect(a?.text).toContain("72%");
    expect(a?.text).toContain(ADVISORY_SWITCH);
  });

  test("a band already reached at an earlier turn-ending stays silent", () => {
    expect(contextAdvisory(jsonl([prompt(), said(72), prompt("next"), said(74)]), {})).toBeNull();
  });

  test("a higher band than any earlier turn-ending fires", () => {
    expect(contextAdvisory(jsonl([prompt(), said(60), prompt("next"), said(72)]), {})?.band).toBe(70);
  });

  test("a tool result is not a turn-ending: the band reached inside this turn still fires", () => {
    expect(contextAdvisory(jsonl([prompt(), said(72), toolResult(), said(74)]), {})?.band).toBe(70);
  });

  test("a compaction re-arms every band", () => {
    expect(contextAdvisory(jsonl([prompt(), said(72), prompt("next"), said(90), boundary(), prompt("after"), said(73)]), {})?.band).toBe(70);
  });

  test("an earlier advisory in the transcript, whatever row carries it, counts as reached", () => {
    const echoed = { type: "attachment", attachment: { type: "hook_additional_context", content: ["[vulpine-report context band 70%] Context is about 71% full"] } };
    expect(contextAdvisory(jsonl([prompt(), said(71), echoed, said(74)]), {})).toBeNull();
    expect(contextAdvisory(jsonl([prompt(), said(71), echoed, said(86)]), {})?.band).toBe(85);
  });

  test("sidechain rows, an empty transcript and the floor are silent", () => {
    expect(contextAdvisory(jsonl([prompt(), said(90, { isSidechain: true }), said(20)]), {})).toBeNull();
    expect(contextAdvisory("", {})).toBeNull();
    expect(contextAdvisory(jsonl([prompt(), said(54)]), {})).toBeNull();
  });

  test(`${ADVISORY_SWITCH}=0 turns it off`, () => {
    expect(contextAdvisory(jsonl([prompt(), said(90)]), { [ADVISORY_SWITCH]: "0" })).toBeNull();
    expect(contextAdvisory(jsonl([prompt(), said(90)]), { [ADVISORY_SWITCH]: "off" })).toBeNull();
    expect(contextAdvisory(jsonl([prompt(), said(90)]), { [ADVISORY_SWITCH]: "1" })?.band).toBe(85);
  });
});

describe("hook outputs stay under the harness's 10,000-character cap", () => {
  test("the advisory and the block reason, at their longest", () => {
    const text = advisoryText({ tokens: 987_654_321, window: 1_000_000, percent: 98_765.4, band: 85 });
    expect(JSON.parse(advisoryOutput(text)).hookSpecificOutput).toEqual({ hookEventName: "Stop", additionalContext: text });
    expect(text.length).toBeLessThan(HOOK_OUTPUT_CAP_CHARS);
    const block = JSON.parse(blockOutput("r".repeat(50_000), text));
    expect(block.decision).toBe("block");
    expect(block.reason.length).toBeLessThan(HOOK_OUTPUT_CAP_CHARS);
    expect(block.reason).toContain("[vulpine-report context band 85%]");
  });
});

describe("judgeStop carries the advisory for a staged mission", () => {
  let ROOT = "";
  let HOME = "";
  let MISSION = "";
  const PANE = { HERDR_ENV: "1", HERDR_PANE_ID: "w4:p2" };
  let n = 0;

  beforeAll(() => {
    ROOT = fixtureDir("vulpine-context-band");
    HOME = join(ROOT, "home");
    mkdirSync(join(HOME, "missions"), { recursive: true });
    MISSION = join(HOME, "missions", "build-3-ghi.md");
    writeFileSync(MISSION, "Objective: build it\n");
  });

  afterAll(() => {
    if (ROOT) removeFixture(ROOT);
  });

  function stage(pct: number): { file: string; deps: StopDeps; reports: string; state: string } {
    n += 1;
    const file = join(ROOT, `t-${n}.jsonl`);
    writeFileSync(file, jsonl([prompt(`Your mission is in the file ${MISSION} — read it in full before doing anything else`), said(pct)]));
    const reports = join(ROOT, `reports-${n}`);
    const state = join(ROOT, `state-${n}`);
    return { file, reports, state, deps: { home: HOME, reportDir: reports, stateDir: state, roomFile: join(ROOT, "room.jsonl"), parentArgs: async () => [] } };
  }
  const stop = (file: string, extra: JsonRecord = {}) => JSON.stringify({ hook_event_name: "Stop", session_id: "s", transcript_path: file, cwd: ROOT, stop_hook_active: false, ...extra });

  test("a block at 72 % carries the advisory inside its reason (no extra turn)", async () => {
    const s = stage(72);
    const out = await judgeStop(stop(s.file), PANE, "claude", s.deps);
    expect(out.action).toBe("block");
    const reason = /* SAFETY: test fixture JSON matches target schema */ JSON.parse(out.stdout).reason as string;
    expect(reason).toContain("submit_task_report");
    expect(reason).toContain("[vulpine-report context band 70%]");
    expect(JSON.parse(readFileSync(join(s.state, "claude-stop-health.json"), "utf8")).context_band).toBe(70);
  });

  test("after the stage reported, a Stop at 88 % gets the advisory as additionalContext", async () => {
    const s = stage(88);
    mkdirSync(s.reports, { recursive: true });
    writeFileSync(join(s.reports, "w4_p2.json"), JSON.stringify({ schema: "vulpine.agent-report/v1", pane_id: "w4:p2", mission_file: MISSION, at: new Date().toISOString(), seq: 1, status: "done" }));
    const out = await judgeStop(stop(s.file), PANE, "claude", s.deps);
    expect(out.action).toBe("allow");
    expect(JSON.parse(out.stdout).hookSpecificOutput.additionalContext).toContain("[vulpine-report context band 85%]");
  });

  test("stop_hook_active, codex, a pane with no mission and a stage below the floor stay silent", async () => {
    const active = stage(90);
    expect((await judgeStop(stop(active.file, { stop_hook_active: true }), PANE, "claude", active.deps)).stdout).toBe("");
    const codex = stage(90);
    const viaCodex = await judgeStop(stop(codex.file), PANE, "codex", codex.deps);
    expect(viaCodex.stdout).not.toContain("context band");
    const plain = join(ROOT, "plain.jsonl");
    writeFileSync(plain, jsonl([prompt("hello"), said(90)]));
    expect((await judgeStop(stop(plain), PANE, "claude", stage(0).deps)).stdout).toBe("");
    const low = stage(40);
    expect(JSON.parse((await judgeStop(stop(low.file), PANE, "claude", low.deps)).stdout).reason).not.toContain("context band");
  });
});
