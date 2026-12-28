import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { judgeStop, MAX_STOP_BLOCKS, stopBlockBudget, type StopDeps } from "./stop-hook.ts";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

let ROOT = "";
let HOME = "";
let WORK = "";
const PANE = { HERDR_ENV: "1", HERDR_PANE_ID: "w4:p2" };

beforeAll(() => {
  ROOT = fixtureDir("vulpine-stop-budget");
  HOME = join(ROOT, "home");
  WORK = join(ROOT, "work");
  mkdirSync(join(HOME, "missions"), { recursive: true });
  mkdirSync(WORK, { recursive: true });
});

afterAll(() => {
  if (ROOT) removeFixture(ROOT);
});

let n = 0;
/** A fresh mission (with an optional goal sidecar and mission line) and its transcript. */
function stage(p: { goal?: JsonRecord | string; line?: string }): { mission: string; transcript: string; deps: StopDeps } {
  n += 1;
  const mission = join(HOME, "missions", `build-${n}-abc.md`);
  writeFileSync(mission, `${p.line ? `${p.line}\n` : ""}Objective: build it\n`);
  const goal = `${mission.slice(0, -3)}.goal.json`;
  rmSync(goal, { force: true });
  if (p.goal !== undefined) writeFileSync(goal, typeof p.goal === "string" ? p.goal : JSON.stringify(p.goal));
  const transcript = join(ROOT, `t-${n}.jsonl`);
  const rows = [
    { type: "user", message: { role: "user", content: `Your mission is in the file ${mission} — read it in full before doing anything else` } },
    { type: "assistant", message: { id: "m1", content: [{ type: "text", text: "I looked around and stopped." }] } },
  ];
  writeFileSync(transcript, `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`);
  const deps: StopDeps = { home: HOME, reportDir: join(ROOT, `reports-${n}`), stateDir: join(ROOT, `state-${n}`), roomFile: join(ROOT, "room.jsonl"), parentArgs: async () => [] };
  return { mission, transcript, deps };
}

const stop = (transcript: string) => JSON.stringify({ hook_event_name: "Stop", session_id: "s", transcript_path: transcript, cwd: WORK, stop_hook_active: false });

/** Stop until the hook stops blocking; the actions in order. */
async function actions(s: { transcript: string; deps: StopDeps }): Promise<string[]> {
  const out: string[] = [];
  for (let i = 0; i < 6; i += 1) {
    const v = await judgeStop(stop(s.transcript), PANE, "claude", s.deps);
    out.push(v.action);
    if (v.action !== "block") break;
  }
  return out;
}

describe("stopBlockBudget reads the record's reminder budget", () => {
  test("the goal sidecar first, then the mission line, else MAX_STOP_BLOCKS; out of bounds is ignored", async () => {
    expect(await stopBlockBudget(stage({ goal: { schema: "herdr.goal/v1", objective: "x", report_reminders: 3 }, line: "Report reminders: 0 (x)" }).mission)).toBe(3);
    expect(await stopBlockBudget(stage({ line: "Report reminders: 1 (the record's budget)" }).mission)).toBe(1);
    expect(await stopBlockBudget(stage({ goal: { report_reminders: 9 } }).mission)).toBe(MAX_STOP_BLOCKS);
    expect(await stopBlockBudget(stage({ goal: "not json", line: "Report reminders: 0 (x)" }).mission)).toBe(0);
    expect(await stopBlockBudget(stage({}).mission)).toBe(MAX_STOP_BLOCKS);
    expect(await stopBlockBudget(join(HOME, "missions", "gone-1-abc.md"))).toBe(MAX_STOP_BLOCKS);
  });
});

describe("judgeStop blocks as often as the record allows, then writes the fallback", () => {
  test("no budget named: MAX_STOP_BLOCKS blocks, then the fallback", async () => {
    expect(await actions(stage({}))).toEqual([...Array(MAX_STOP_BLOCKS).fill("block"), "fallback"]);
  });

  test("report_reminders 0 in the goal sidecar: no block, the fallback at once", async () => {
    expect(await actions(stage({ goal: { schema: "herdr.goal/v1", objective: "build it", report_reminders: 0 } }))).toEqual(["fallback"]);
  });

  test("report_reminders 3: three blocks, then the fallback", async () => {
    expect(await actions(stage({ goal: { schema: "herdr.goal/v1", objective: "build it", report_reminders: 3 } }))).toEqual(["block", "block", "block", "fallback"]);
  });

  test("the mission's `Report reminders: 1` line when no sidecar names one: one block", async () => {
    expect(await actions(stage({ line: "Report reminders: 1 (the record's budget)" }))).toEqual(["block", "fallback"]);
  });
});
