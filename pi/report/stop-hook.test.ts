import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { existsSync, mkdirSync, readFileSync, utimesSync, writeFileSync } from "node:fs";
import path, { join } from "node:path";
import { interjectedCount, judgeStop, MAX_STOP_BLOCKS, type StopDeps } from "./stop-hook.ts";
import { fixtureDir, realTool, removeFixture, runChild, runSync } from "../testkit/process-runner.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const HERE = path.dirname(new URL(import.meta.url).pathname);
const REPO_ROOT = path.resolve(HERE, "..", "..", "..");
const NODE = realTool("node");

let ROOT = "";
let HOME = "";
let REPORTS = "";
let STATE = "";
let MISSION = "";
let WORK = "";
let BUNDLE = "";

const PANE = { HERDR_ENV: "1", HERDR_PANE_ID: "w4:p2" };

function transcript(name: string, finalText: string, extraUser: string[] = []): string {
  const file = join(ROOT, `${name}.jsonl`);
  const rows = [
    { type: "user", message: { role: "user", content: `Your mission is in the file ${MISSION} — read it in full before doing anything else` } },
    { type: "assistant", message: { id: "m1", content: [{ type: "tool_use", id: "t1", name: "Bash", input: { command: "bun test" } }] } },
    { type: "user", message: { role: "user", content: [{ type: "tool_result", tool_use_id: "t1", content: "12 pass" }] } },
    { type: "user", isMeta: true, message: { role: "user", content: "<local-command-caveat>meta</local-command-caveat>" } },
    { type: "assistant", message: { id: "m2", content: [{ type: "tool_use", id: "t2", name: "Read", input: { file_path: "/x" } }] } },
    { type: "user", message: { role: "user", content: [{ type: "tool_result", tool_use_id: "t2", content: "text" }] } },
    ...extraUser.map((t) => ({ type: "user", message: { role: "user", content: t } })),
    { type: "assistant", message: { id: "m3", content: [{ type: "text", text: finalText }] } },
  ];
  writeFileSync(file, rows.map((r) => JSON.stringify(r)).join("\n") + "\n");
  return file;
}

function payload(file: string, extra: JsonRecord = {}): string {
  return JSON.stringify({ hook_event_name: "Stop", session_id: "sess-1", transcript_path: file, cwd: WORK, stop_hook_active: false, ...extra });
}

function deps(extra: Partial<StopDeps> = {}): StopDeps {
  return { home: HOME, reportDir: REPORTS, stateDir: STATE, roomFile: join(ROOT, "room.jsonl"), parentArgs: async () => [], ...extra };
}

let fresh = 0;
/** A fresh report folder and carrier state per case (inside the fixture; removeFixture clears them all). */
function reset(): void {
  fresh += 1;
  REPORTS = join(ROOT, `agent-reports-${fresh}`);
  STATE = join(ROOT, `carrier-${fresh}`);
}

const report = () => JSON.parse(readFileSync(join(REPORTS, "w4_p2.json"), "utf8"));

beforeAll(() => {
  ROOT = fixtureDir("vulpine-report-stop");
  HOME = join(ROOT, "home");
  REPORTS = join(ROOT, "agent-reports");
  STATE = join(ROOT, "carrier");
  WORK = join(ROOT, "work");
  mkdirSync(join(HOME, "missions"), { recursive: true });
  mkdirSync(WORK, { recursive: true });
  MISSION = join(HOME, "missions", "build-2-def.md");
  writeFileSync(MISSION, "Objective: build it\n");
  BUNDLE = join(ROOT, "bundle", "vulpine-report-stop.mjs");
  const built = runSync(realTool("bun")!, ["build", join(HERE, "stop-hook.ts"), "--target", "node", "--outfile", BUNDLE], { cwd: REPO_ROOT });
  if (built.status !== 0) throw new Error(`bun build failed: ${built.stderr}`);
});

afterAll(() => {
  if (ROOT) removeFixture(ROOT);
});

describe("the gate", () => {
  test("outside a pane: nothing printed, nothing written, the turn ends", async () => {
    reset();
    const out = await judgeStop(payload(transcript("t0", "All done.")), { HOME }, "claude", deps());
    expect(out).toMatchObject({ stdout: "", action: "skip", detail: "not_in_pane" });
    expect(existsSync(join(REPORTS, "w4_p2.json"))).toBe(false);
  });

  test("a pane with no staged mission (an interactive session in a herdr pane) is never blocked", async () => {
    reset();
    const file = join(ROOT, "plain.jsonl");
    writeFileSync(file, `${JSON.stringify({ type: "user", message: { role: "user", content: "hello" } })}\n`);
    const out = await judgeStop(payload(file), PANE, "claude", deps());
    expect(out).toMatchObject({ stdout: "", action: "skip", detail: "no_mission" });
  });

  test("another event or a payload that is not JSON passes", async () => {
    expect((await judgeStop("not json", PANE, "claude", deps())).action).toBe("skip");
    expect((await judgeStop(payload(transcript("t1", "x"), { hook_event_name: "PreToolUse" }), PANE, "claude", deps())).action).toBe("skip");
  });
});

describe("a staged mission's Stop", () => {
  test("a fresh report for this mission already there: the turn ends", async () => {
    reset();
    mkdirSync(REPORTS, { recursive: true });
    writeFileSync(join(REPORTS, "w4_p2.json"), JSON.stringify({ schema: "vulpine.agent-report/v1", pane_id: "w4:p2", mission_file: MISSION, at: new Date().toISOString(), seq: 1, status: "done" }));
    const out = await judgeStop(payload(transcript("t2", "Finished.")), PANE, "claude", deps());
    expect(out).toMatchObject({ stdout: "", action: "allow", detail: "reported" });
  });

  test("an older mission's report in the reused pane does not count: the stop is blocked", async () => {
    reset();
    mkdirSync(REPORTS, { recursive: true });
    writeFileSync(join(REPORTS, "w4_p2.json"), JSON.stringify({ schema: "vulpine.agent-report/v1", pane_id: "w4:p2", mission_file: "/old/mission.md", at: "2020-01-01T00:00:00Z", seq: 4, status: "done" }));
    const out = await judgeStop(payload(transcript("t3", "I think it works.")), PANE, "claude", deps());
    expect(out.action).toBe("block");
    const decision = JSON.parse(out.stdout);
    expect(decision.decision).toBe("block");
    expect(decision.reason).toContain("submit_task_report");
    expect(decision.reason).toContain("REPORT: {");
  });

  test(`no report: blocked at most ${MAX_STOP_BLOCKS} times, then the fallback report is written`, async () => {
    reset();
    const file = transcript("t4", "Changed the parser and the tests pass. done");
    for (let i = 0; i < MAX_STOP_BLOCKS; i += 1) expect((await judgeStop(payload(file), PANE, "claude", deps())).action).toBe("block");
    const out = await judgeStop(payload(file), PANE, "claude", deps());
    expect(out).toMatchObject({ stdout: "", action: "fallback" });
    const r = report();
    expect(r.schema).toBe("vulpine.agent-report/v1");
    expect(r.status).toBe("done");
    expect(r.agent).toBe("claude");
    expect(r.carrier).toBe("stop-hook");
    expect(r.mission_file).toBe(MISSION);
    expect(r.session_path).toBe(file);
    expect(r.summary).toBe("Changed the parser and the tests pass. done");
    expect(r.evidence).toEqual([{ kind: "manual-notes", text: `stop hook: the agent ended without submit_task_report; transcript ${file}; interjected 0` }]);
  });

  test("stop_hook_active (the loop guard): never a second block in the same chain", async () => {
    reset();
    const out = await judgeStop(payload(transcript("t5", "Could not finish, blocked"), { stop_hook_active: true }), PANE, "claude", deps());
    expect(out.action).toBe("fallback");
    expect(report().status).toBe("blocked");
    expect(report().blocked_on).toBeTruthy();
  });

  test("a final word that is neither done nor blocked falls back to incomplete", async () => {
    reset();
    await judgeStop(payload(transcript("t6", "done"), { stop_hook_active: true }), PANE, "claude", deps());
    expect(report().status).toBe("done");
    expect(report().summary).toContain("ended its turn saying done without calling submit_task_report");
    reset();
    await judgeStop(payload(transcript("t7", "Here is what I looked at so far."), { stop_hook_active: true }), PANE, "claude", deps());
    expect(report().status).toBe("incomplete");
  });

  test("a valid REPORT: line in the final message is the report (validated by vulpine-report)", async () => {
    reset();
    const line = 'REPORT: {"status":"done","summary":"Reviewed the diff; it is sound.","evidence":[{"kind":"review-findings","text":"no issues"}],"verdict":"ACCEPT"}';
    const out = await judgeStop(payload(transcript("t8", `Review complete.\n${line}`)), PANE, "claude", deps());
    expect(out).toMatchObject({ stdout: "", action: "report" });
    expect(report().review_verdict).toBe("ACCEPT");
    expect(report().carrier).toBe("stop-hook");
    expect(report().seq).toBe(1);
  });

  test("a REPORT: line the validator refuses blocks with the refusal", async () => {
    reset();
    const out = await judgeStop(payload(transcript("t9", 'REPORT: {"status":"done","summary":"Fixed it."}')), PANE, "claude", deps());
    expect(out.action).toBe("block");
    expect(JSON.parse(out.stdout).reason).toContain("a done report needs at least one evidence item");
  });

  test("codex: last_assistant_message carries the text; the mission comes from the parent's argv", async () => {
    reset();
    const out = await judgeStop(
      JSON.stringify({ hook_event_name: "Stop", session_id: "c1", turn_id: "t", cwd: WORK, last_assistant_message: 'ok\nREPORT: {"status":"incomplete","summary":"Half the tests are written."}' }),
      PANE,
      "codex",
      deps({ parentArgs: async () => [`codex Your mission is in the file ${MISSION} — read it`] }),
    );
    expect(out.action).toBe("report");
    expect(report().agent).toBe("codex");
    expect(report().status).toBe("incomplete");
  });

  test("the health file says the hook ran, on every run", async () => {
    reset();
    await judgeStop(payload(transcript("t10", "x")), PANE, "claude", deps());
    const health = JSON.parse(readFileSync(join(STATE, "claude-stop-health.json"), "utf8"));
    expect(health).toMatchObject({ agent: "claude", last_event: "Stop", last_action: "block", pane_id: "w4:p2", error: null });
    expect(typeof health.last_seen).toBe("string");
  });
});

describe("interjected", () => {
  test("only string user messages after the mission pointer count; meta lines and tool results never", () => {
    expect(interjectedCount(readFileSync(transcript("i1", "x"), "utf8"))).toBe(0);
    expect(interjectedCount(readFileSync(transcript("i2", "x", ["please also fix the docs", "thanks"]), "utf8"))).toBe(2);
  });
});

describe.skipIf(NODE === null)("the bundle (node, as the hook table runs it)", () => {
  const run = (env: NodeJS.ProcessEnv, stdin: string) =>
    new Promise<{ code: number; stdout: string; stderr: string }>((resolve, reject) => {
      const child = runChild(NODE!, [BUNDLE, "--agent", "claude"], { env, cwd: WORK });
      let stdout = "";
      let stderr = "";
      child.stdout!.on("data", (d) => (stdout += d));
      child.stderr!.on("data", (d) => (stderr += d));
      child.on("error", reject);
      child.on("close", (code) => resolve({ code: code ?? -1, stdout, stderr }));
      child.stdin!.end(stdin);
    });

  test("blocks with JSON on stdout and exit 0 in a pane; exit 0 and silence outside one", async () => {
    reset();
    const env = { PATH: "/usr/bin:/bin", HOME, VULPINE_AGENT_REPORT_DIR: REPORTS, VULPINE_ROOM_FILE: join(ROOT, "room.jsonl") };
    const file = transcript("b1", "Working on it.");
    const inPane = await run({ ...env, ...PANE }, payload(file));
    expect(inPane.code).toBe(0);
    expect(JSON.parse(inPane.stdout).decision).toBe("block");
    const outside = await run(env, payload(file));
    expect(outside).toEqual({ code: 0, stdout: "", stderr: "" });
  });

  test("a mission file touched after a report makes that report stale", async () => {
    reset();
    mkdirSync(REPORTS, { recursive: true });
    writeFileSync(join(REPORTS, "w4_p2.json"), JSON.stringify({ schema: "vulpine.agent-report/v1", pane_id: "w4:p2", mission_file: MISSION, at: "2020-01-01T00:00:00Z", seq: 1, status: "done" }));
    const now = new Date();
    utimesSync(MISSION, now, now);
    const out = await judgeStop(payload(transcript("b2", "Done here.")), PANE, "claude", deps());
    expect(out.action).toBe("block");
  });
});
