import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, utimesSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import { recordToolRun, runEvidenceFor, runRowFrom, toolResponseResult } from "./tool-hook.ts";

const PANE_ID = "w4:p3";
const now = new Date("2026-10-15T09:00:00Z");
let ROOT = "";
let MISSION = "";
const pane = () => ({ HERDR_ENV: "1", HERDR_PANE_ID: PANE_ID, VULPINE_STAGE_MISSION: MISSION });
const codexBash = (command: unknown, tool_response: unknown) => ({
  hook_event_name: "PostToolUse",
  session_id: "codex-1",
  turn_id: "t1",
  tool_name: "Bash",
  tool_use_id: "call_1",
  tool_input: { command },
  tool_response,
});

beforeAll(() => {
  ROOT = fixtureDir("vulpine-report-codex-tool");
  mkdirSync(join(ROOT, "missions"), { recursive: true });
  MISSION = join(ROOT, "missions", "build-1-abc.md");
  writeFileSync(MISSION, "Objective: build it\n");
  const past = new Date(Date.now() - 60_000);
  utimesSync(MISSION, past, past);
});

afterAll(() => {
  if (ROOT) removeFixture(ROOT);
});

describe("toolResponseResult reads codex's and claude's responses", () => {
  test("a string with codex's exit line, an exit field, an output field, claude's stdout/stderr", () => {
    expect(toolResponseResult("Exit code: 1\nWall time: 2.1 seconds\nOutput:\n 3 pass\n 1 fail\n")).toMatchObject({ exit: 1 });
    expect(toolResponseResult("Process exited with code 0\n 4 pass")).toMatchObject({ exit: 0 });
    expect(toolResponseResult("no exit stated")).toEqual({ output: "no exit stated", exit: null });
    expect(toolResponseResult({ exit_code: 2, output: "boom" })).toEqual({ output: "boom", exit: 2 });
    expect(toolResponseResult({ exitCode: 0, stdout: "ok", stderr: "" })).toEqual({ output: "ok\n", exit: 0 });
    expect(toolResponseResult({ formatted_output: "Exit code: 101\n" })).toMatchObject({ exit: 101 });
    expect(toolResponseResult({ stdout: "Exit code: 1\n", stderr: "" })).toMatchObject({ exit: null });
    expect(toolResponseResult(null)).toEqual({ output: "", exit: null });
  });
});

describe("a codex PostToolUse as a spool row", () => {
  test("a passing test run: check-pass with exit 0 and the runner's counts", () => {
    const row = runRowFrom(codexBash("bun test x.test.ts", "Exit code: 0\nOutput:\n 12 pass\n 0 fail\n"), pane(), now);
    expect(row).toMatchObject({ mission: MISSION, session: "codex-1", outcome: "check-pass", check: { command: "bun test x.test.ts", exit_code: 0, verdict: "pass" } });
  });

  test("a failed test run comes in as PostToolUse: check-fail with codex's exit", () => {
    const row = runRowFrom(codexBash("bun test x.test.ts", { exit_code: 1, output: " 11 pass\n 1 fail\n" }), pane(), now);
    expect(row).toMatchObject({ outcome: "check-fail", check: { exit_code: 1, verdict: "fail" } });
  });

  test("an argv command: a `bash -lc <script>` is its script; another argv is its words", () => {
    expect(runRowFrom(codexBash(["bash", "-lc", "cargo test -p protocol"], "Exit code: 0\n"), pane(), now)?.check?.command).toBe("cargo test -p protocol");
    expect(runRowFrom(codexBash(["/bin/zsh", "-c", "pytest -q"], "Exit code: 0\n"), pane(), now)?.check?.command).toBe("pytest -q");
    expect(runRowFrom(codexBash(["pytest", "-q"], "Exit code: 0\n"), pane(), now)?.check?.command).toBe("pytest -q");
  });

  test("apply_patch is a mutation; a failed one changed nothing; a read is nothing", () => {
    const patch = { hook_event_name: "PostToolUse", session_id: "codex-1", tool_name: "apply_patch", tool_input: { command: "*** Begin Patch\n*** Update File: a.ts\n*** End Patch" } };
    expect(runRowFrom({ ...patch, tool_response: "Success. Updated the following files:\nM a.ts" }, pane(), now)).toMatchObject({ outcome: "mutation" });
    expect(runRowFrom({ ...patch, tool_response: { exit_code: 1, output: "patch failed" } }, pane(), now)).toBeNull();
    expect(runRowFrom(codexBash("ls -la", "Exit code: 0\n"), pane(), now)).toBeNull();
  });

  test("recorded into the pane's spool and replayed as the report's run evidence", async () => {
    const home = join(ROOT, "home");
    expect(await recordToolRun(JSON.stringify(codexBash("bun test x.test.ts", "Exit code: 1\n 1 fail\n")), pane(), { home, now: () => now })).toBe("recorded");
    expect(await recordToolRun(JSON.stringify(codexBash("bun test x.test.ts", "Exit code: 0\n 2 pass\n 0 fail\n")), pane(), { home, now: () => now })).toBe("recorded");
    expect(await recordToolRun(JSON.stringify(codexBash("bun test x.test.ts", "Exit code: 0\n")), { HERDR_PANE_ID: PANE_ID }, { home })).toBe("skipped");
    const evidence = await runEvidenceFor(home, PANE_ID, MISSION);
    expect(evidence).not.toBeNull();
    expect(JSON.stringify(evidence)).toContain("bun test x.test.ts");
  });
});
