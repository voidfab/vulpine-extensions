import { describe, expect, test } from "bun:test";
import { mkdirSync, readdirSync, readFileSync, realpathSync, statSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import vulpineReport, {
  buildReport,
  developerPath,
  developerPathDirs,
  checkSummary,
  classifyToolResult,
  emptyEvidence,
  emptyUsageAccumulator,
  enabled,
  exitCodeFrom,
  extractPromptFacts,
  gitProvenance,
  handoffForCwd,
  isSubagentEnv,
  missionSlug,
  parseMaxTurns,
  recordMessageUsage,
  summarizeUsage,
  testCounts,
  evidenceRecord,
  recordOutcome,
  redactCall,
  resultText,
  verifiedVerdict,
  goalFileForMission,
  missionFileFromArgv,
  parseGoalRecord,
  reportFileStem,
  roomFile,
  roomRowForReport,
  validateReportInput,
} from "./index.ts";
import { fixtureDir, realTool, removeFixture, runSync } from "../testkit/process-runner.ts";

/** git in a throwaway repo, through the shared runner (/usr/bin/git by its own path); throws on a non-zero exit. */
function gitIn(repo: string, env: NodeJS.ProcessEnv): (...args: string[]) => string {
  return (...args) => {
    const r = runSync(realTool("git")!, ["-C", repo, ...args], {
      env: { ...env, GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null" },
    });
    if (r.status !== 0) throw new Error(`git ${args.join(" ")} exited ${r.status}: ${r.stderr}`);
    return r.stdout.trim();
  };
}

describe("validateReportInput", () => {
  test("a done report needs a real summary and evidence", () => {
    expect(validateReportInput({ status: "done", summary: "done" })).toEqual({
      ok: false,
      error: "summary must describe what was done, not just say done",
    });
    expect(validateReportInput({ status: "done", summary: "Fixed the probe timeout." })).toEqual({
      ok: false,
      error: "a done report needs at least one evidence item (tests-run, changed-files, commands-run, …)",
    });
    expect(
      validateReportInput({
        status: "done",
        summary: "Fixed the fleet probe timeout and added a test.",
        evidence: [{ kind: "tests-run", text: "cargo test fleet: 12 passed" }],
      }),
    ).toEqual({ ok: true });
  });

  test("a blocked report must say what it is blocked on", () => {
    expect(validateReportInput({ status: "blocked", summary: "Cannot continue." })).toEqual({
      ok: false,
      error: "a blocked report must say what it is blocked on (blocked_on)",
    });
    expect(
      validateReportInput({ status: "blocked", summary: "Cannot continue.", blocked_on: "the API key decision" }),
    ).toEqual({ ok: true });
  });

  test("control characters, bad kinds and oversize lists are refused", () => {
    expect(validateReportInput({ status: "incomplete", summary: "half\x1b[2Jdone" }).ok).toBe(false);
    expect(
      validateReportInput({ status: "done", summary: "Shipped.", evidence: [{ kind: "vibes", text: "felt good" }] }).ok,
    ).toBe(false);
    expect(validateReportInput({ status: "incomplete", summary: "Stopped early.", next_steps: Array.from({ length: 9 }, () => "x") }).ok).toBe(false);
    expect(validateReportInput({ status: "nope", summary: "x" }).ok).toBe(false);
  });

  test("structured review-finding evidence item enforces the closed schema", () => {
    const valid = {
      title: "Missing guard",
      body: "Validate input before indexing.",
      priority: "P1",
      confidence: 0.85,
      category: "bug",
      code_location: { file_path: "src/app.ts", line: 12 },
    };
    expect(
      validateReportInput({
        status: "done",
        summary: "Reviewed the slice and found one bug.",
        verdict: "REVISE",
        evidence: [{ kind: "review-finding", text: JSON.stringify(valid) }],
      }),
    ).toEqual({ ok: true });
    expect(
      validateReportInput({
        status: "done",
        summary: "Reviewed with detailed body.",
        verdict: "REVISE",
        evidence: [{ kind: "review-finding", text: JSON.stringify({ ...valid, body: "x".repeat(2000) }) }],
      }),
    ).toEqual({ ok: true });
    expect(
      validateReportInput({
        status: "done",
        summary: "Reviewed.",
        evidence: [{ kind: "review-finding", text: "not json" }],
      }),
    ).toEqual({ ok: false, error: "review-finding text must be valid JSON" });
    expect(
      validateReportInput({
        status: "done",
        summary: "Reviewed.",
        evidence: [{ kind: "review-finding", text: JSON.stringify({ ...valid, extra: 1 }) }],
      }),
    ).toEqual({ ok: false, error: "unknown review-finding property: extra" });
    expect(
      validateReportInput({
        status: "done",
        summary: "Reviewed.",
        evidence: [{ kind: "review-finding", text: JSON.stringify({ ...valid, code_location: { file_path: "a.ts", line: 0 } }) }],
      }).ok,
    ).toBe(false);
  });
});

describe("buildReport", () => {
  test("collapses whitespace and carries the pane context", () => {
    const report = buildReport(
      {
        status: "done",
        summary: "Fixed  the\nprobe.",
        evidence: [{ kind: "changed-files", text: "fleet.rs\n(7 lines)" }],
        next_steps: ["  review the diff "],
      },
      { pane_id: "w1:pJ", seq: 1, at: "2026-09-13T15:00:00Z", cwd: "/work", session_path: "/s.jsonl", mission_file: null, first_report: true },
    );
    expect(report.schema).toBe("vulpine.agent-report/v1");
    expect(report.summary).toBe("Fixed the probe.");
    expect(report.evidence).toEqual([{ kind: "changed-files", text: "fleet.rs (7 lines)" }]);
    expect(report.next_steps).toEqual(["review the diff"]);
    expect(report.blocked_on).toBeNull();
    expect(report.pane_id).toBe("w1:pJ");
    expect(report.first_report).toBe(true);
  });
});

describe("file naming and gating", () => {
  test("pane ids name the report file; anything else is refused", () => {
    expect(reportFileStem("w1:pJ")).toBe("w1_pJ");
    expect(reportFileStem("w12:p7")).toBe("w12_p7");
    expect(reportFileStem("../etc")).toBeNull();
    expect(reportFileStem("w1:p1/..")).toBeNull();
  });

  test("the extension is only live inside a herdr pane", () => {
    expect(enabled({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p3" })).toBe(true);
    expect(enabled({ HERDR_ENV: "1" })).toBe(false);
    expect(enabled({ HERDR_PANE_ID: "w1:p3" })).toBe(false);
    expect(enabled({ HERDR_ENV: "1", HERDR_PANE_ID: "nope" })).toBe(false);
  });

  test("the mission file is read off the pointer argv", () => {
    expect(
      missionFileFromArgv([
        "pi",
        "Your mission is in the file /Users/someone/.local/state/vulpine/herdr-missions/hello-abc.md — read it in full before doing anything else.",
      ]),
    ).toBe("/Users/someone/.local/state/vulpine/herdr-missions/hello-abc.md");
    expect(missionFileFromArgv(["pi", "reply with done"])).toBeNull();
  });
});

describe("developer PATH", () => {
  const dirs = developerPathDirs("/Users/someone", "someone");

  test("cargo and the mise shims are appended after the pane's own PATH, never ahead of it", () => {
    const herdrPath = "/Users/someone/.local/bin:/opt/homebrew/bin:/run/current-system/sw/bin:/usr/bin:/bin";
    const out = developerPath(herdrPath, dirs, () => true).split(":");
    expect(out.slice(0, 5)).toEqual(herdrPath.split(":"));
    expect(out).toContain("/Users/someone/.cargo/bin");
    expect(out.indexOf("/Users/someone/.local/share/mise/shims")).toBeLessThan(out.indexOf("/Users/someone/.cargo/bin"));
    expect(new Set(out).size).toBe(out.length);
  });

  test("a missing dir is skipped and an empty PATH still gets the system dirs", () => {
    const out = developerPath("", dirs, (d) => !d.includes(".cargo") && !d.startsWith("/opt/homebrew")).split(":");
    expect(out).toContain("/usr/bin");
    expect(out).not.toContain("/Users/someone/.cargo/bin");
    expect(out).not.toContain("/opt/homebrew/bin");
  });

  test("loading inside a herdr pane puts ~/.cargo/bin on the PATH pi's bash tool spawns with", () => {
    const home = fixtureDir("vulpine-report-path");
    mkdirSync(path.join(home, ".cargo/bin"), { recursive: true });
    const saved = { PATH: process.env.PATH, HOME: process.env.HOME, HERDR_ENV: process.env.HERDR_ENV, HERDR_PANE_ID: process.env.HERDR_PANE_ID, DIR: process.env.VULPINE_AGENT_REPORT_DIR };
    try {
      Object.assign(process.env, { PATH: "/usr/bin:/bin", HOME: home, HERDR_ENV: "1", HERDR_PANE_ID: "w1:p1E", VULPINE_AGENT_REPORT_DIR: path.join(home, "reports") });
      vulpineReport({ on: () => {}, registerTool: () => {} });
      const out = (process.env.PATH ?? "").split(":");
      expect(out.slice(0, 2)).toEqual(["/usr/bin", "/bin"]);
      expect(out.at(-1)).toBe(path.join(home, ".cargo/bin"));
    } finally {
      for (const [k, v] of Object.entries({ PATH: saved.PATH, HOME: saved.HOME, HERDR_ENV: saved.HERDR_ENV, HERDR_PANE_ID: saved.HERDR_PANE_ID, VULPINE_AGENT_REPORT_DIR: saved.DIR })) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      removeFixture(home);
    }
  });
});

describe("room line", () => {
  test("a report becomes a bounded room line: who, status, the summary, never evidence", () => {
    const report = buildReport(
      {
        status: "blocked",
        summary: "Stopped at the schema question.",
        blocked_on: "which field name the receipt should carry",
        evidence: [{ kind: "changed-files", text: "src/secret/path.rs" }],
        references: ["sha 0123456789abcdef"],
      },
      { pane_id: "w1:pK", seq: 2, at: "2026-09-13T20:30:00Z", cwd: "/w/vulpine-workbenches/fleet-probe", session_path: null, mission_file: null, first_report: false },
    );
    const row = roomRowForReport(report);
    expect(row).toEqual({
      at: "2026-09-13T20:30:00Z",
      from: "pi:w1:pK",
      kind: "report",
      status: "blocked",
      seq: 2,
      cwd: "/w/vulpine-workbenches/fleet-probe",
      text: "blocked: Stopped at the schema question. — blocked on: which field name the receipt should carry",
    });
    expect(JSON.stringify(row)).not.toContain("secret");
    expect(JSON.stringify(row)).not.toContain("0123456789abcdef");
    const long = buildReport(
      { status: "done", summary: "x".repeat(400), evidence: [{ kind: "tests-run", text: "ok" }] },
      { pane_id: "w1:pK", seq: 1, at: "2026-09-13T20:30:00Z", cwd: "/w", session_path: null, mission_file: null, first_report: true },
    );
    expect((/* SAFETY: test fixture narrows runtime value to asserted type */ roomRowForReport(long).text as string).length).toBe(300);
  });

  test("the room file sits in the state folder, overridable for tests", () => {
    expect(roomFile("/home/x")).toBe("/home/x/.local/state/vulpine/herdr-room.jsonl");
    process.env.VULPINE_ROOM_FILE = "/workbench/fixtures/r.jsonl";
    try {
      expect(roomFile("/home/x")).toBe("/workbench/fixtures/r.jsonl");
    } finally {
      delete process.env.VULPINE_ROOM_FILE;
    }
  });
});

describe("goal record", () => {
  test("the sidecar sits beside the mission file and is shape-checked", () => {
    expect(goalFileForMission("/x/herdr-missions/hello-abc.md")).toBe("/x/herdr-missions/hello-abc.goal.json");
    expect(goalFileForMission(null)).toBeNull();
    expect(parseGoalRecord(JSON.stringify({ schema: "herdr.goal/v1", objective: "fix it", acceptance: ["tests pass", 3], constraints: [] }))).toEqual({
      objective: "fix it",
      acceptance: ["tests pass"],
      constraints: [],
    });
    expect(parseGoalRecord(JSON.stringify({ schema: "other", objective: "x" }))).toBeNull();
    expect(parseGoalRecord("{")).toBeNull();
  });
});

describe("run evidence", () => {
  test("tool calls classify as mutation, check, read or unknown", () => {
    expect(classifyToolResult("edit", { path: "a.rs" }, false)).toBe("mutation");
    expect(classifyToolResult("write", { path: "a.rs" }, false)).toBe("mutation");
    expect(classifyToolResult("read", { path: "a.rs" }, false)).toBe("read");
    expect(classifyToolResult("bash", { command: "cargo test -p vulpine-protocol" }, false)).toBe("check-pass");
    expect(classifyToolResult("bash", { command: "cargo test -p vulpine-protocol" }, true)).toBe("check-fail");
    expect(classifyToolResult("bash", { command: "bun test" }, false)).toBe("check-pass");
    expect(classifyToolResult("bash", { command: "git status" }, false)).toBe("read");
    expect(classifyToolResult("bash", { command: "rm -rf build" }, false)).toBe("mutation");
    expect(classifyToolResult("submit_task_report", { status: "done" }, false)).toBe("unknown");
  });

  test("a runner's own summary in the output counts even when the command hides the runner", () => {
    expect(checkSummary("running 3 tests\ntest result: ok. 3 passed; 0 failed\n")).toBe("pass");
    expect(checkSummary("test result: FAILED. 2 passed; 1 failed\n")).toBe("fail");
    expect(checkSummary("Tests:       2 failed, 10 passed, 12 total\n")).toBe("fail");
    expect(checkSummary("======== 4 passed in 0.12s ========\n")).toBe("pass");
    expect(checkSummary(" 12 pass\n 0 fail\n")).toBe("pass");
    expect(checkSummary(" 11 pass\n 1 fail\n")).toBe("fail");
    expect(checkSummary("src/a.ts(3,1): error TS2322: nope")).toBe("fail");
    expect(checkSummary("hello")).toBeUndefined();
    expect(classifyToolResult("bash", { command: "python run_checks.py" }, false, "===== 4 passed in 0.1s =====")).toBe("check-pass");
  });

  test("a bash command that writes a file is a mutation", () => {
    const bash = (command: string) => classifyToolResult("bash", { command }, false);
    expect(bash("printf '%s\\n' 'Evidence-gap mission completed.' >> notes-evidence.md")).toBe("mutation");
    expect(bash("echo hi > NOTES.md")).toBe("mutation");
    expect(bash("cat <<EOF > src/a.ts\nconst x = a > b;\nEOF")).toBe("mutation");
    expect(bash("echo line | tee -a notes.md")).toBe("mutation");
    expect(bash("sed -i '' 's/a/b/' src/a.ts")).toBe("mutation");
    expect(bash("cd /w/x && touch a.txt")).toBe("mutation");
    expect(bash("mkdir -p src/new && cp a.ts src/new/")).toBe("mutation");
    expect(bash("mv a.ts b.ts")).toBe("mutation");
    expect(bash("git apply fix.patch")).toBe("mutation");
    expect(bash("patch -p1 < fix.diff")).toBe("mutation");
    expect(bash("find . -name '*.orig' | xargs rm")).toBe("mutation");
    expect(bash("xargs command rm")).toBe("mutation");
    expect(bash("xargs env MODE=test command rm")).toBe("mutation");
    expect(bash("xargs command git status")).toBe("unknown");
    expect(bash("echo x >> notes.md && bun test")).toBe("mutation");
    expect(bash("ls missing 2>/dev/null")).toBe("read");
    expect(bash("echo oops >&2")).toBe("read");
    expect(bash("cargo test 2>&1 | tail -20")).toBe("check-pass");
    expect(bash("cargo test > ${TMPDIR}/cargo.log 2>&1")).toBe("check-pass");
    expect(bash("bun test | tee /dev/stderr")).toBe("check-pass");
    expect(bash("grep -n 'a > b' src/a.ts")).toBe("read");
    expect(bash("echo \"x >> y\"")).toBe("read");
    expect(bash("python3 - <<'EOF'\nif a > b: print(1)\nEOF")).toBe("unknown");
    expect(bash("git diff > /dev/null; git status")).toBe("read");
  });

  test("an append with no check after it reads unverified, not no_mutations", () => {
    const evidence = emptyEvidence();
    const input = { command: "printf '%s\\n' 'done' >> notes-evidence.md" };
    recordOutcome(evidence, classifyToolResult("bash", input, false), input);
    expect(evidenceRecord(evidence)).toMatchObject({ mutations: 1, verified: "unverified" });
  });

  test("the verdict reads the checks that ran AFTER the last edit", () => {
    const evidence = emptyEvidence();
    expect(verifiedVerdict(evidence)).toBe("no_mutations");
    recordOutcome(evidence, "check-pass", { command: "cargo test" });
    recordOutcome(evidence, "mutation", { path: "a.rs" });
    expect(verifiedVerdict(evidence)).toBe("unverified");
    recordOutcome(evidence, "check-fail", { command: "cargo test --token abc123" });
    expect(verifiedVerdict(evidence)).toBe("check_failed");
    recordOutcome(evidence, "check-pass", { command: "cargo test" });
    expect(verifiedVerdict(evidence)).toBe("verified");
    const record = evidenceRecord(evidence);
    expect(record).toMatchObject({ mutations: 1, checks_passed: 2, checks_failed: 1, checks_before_mutation: 1, fresh_checks_passed: 1, fresh_checks_failed: 1, verified: "verified" });
    expect(record.checks[1].call).toBe("cargo test --token ***");
  });

  test("the record rides the report and secrets are masked", () => {
    expect(redactCall("curl -H 'Authorization: Bearer sk-live-1' https://x")).toBe("curl -H 'Authorization: Bearer ***' https://x");
    expect(resultText([{ type: "text", text: "a" }, { type: "image", data: "…" }, { type: "text", text: "b" }])).toBe("a\nb");
    const evidence = emptyEvidence();
    recordOutcome(evidence, "mutation", {});
    const report = buildReport(
      { status: "done", summary: "Edited a file.", evidence: [{ kind: "changed-files", text: "a.rs" }] },
      { pane_id: "w1:p2", seq: 1, at: "2026-09-21T08:00:00Z", cwd: "/w/x", session_path: null, mission_file: null, first_report: true, run_evidence: evidenceRecord(evidence) },
    );
    expect(report.run_evidence).toMatchObject({ mutations: 1, verified: "unverified" });
    const without = buildReport(
      { status: "done", summary: "Edited a file.", evidence: [{ kind: "changed-files", text: "a.rs" }] },
      { pane_id: "w1:p2", seq: 1, at: "2026-09-21T08:00:00Z", cwd: "/w/x", session_path: null, mission_file: null, first_report: true },
    );
    expect("run_evidence" in without).toBe(false);
  });
});

describe("re-provable reports", () => {
  test("the bash tool's exit code is read off its status line", () => {
    expect(exitCodeFrom("ok\n", false)).toBe(0);
    expect(exitCodeFrom("boom\n\nCommand exited with code 101", true)).toBe(101);
    expect(exitCodeFrom("zsh: command not found: cargo\n\nCommand exited with code 127", true)).toBe(127);
    expect(exitCodeFrom("\n\nCommand timed out after 30 seconds", true)).toBeNull();
  });

  test("runner summaries become pass / fail / filtered counts", () => {
    const cargo = [
      "test result: ok. 172 passed; 0 failed; 6 ignored; 0 measured; 0 filtered out; finished in 1.2s",
      "test result: ok. 3 passed; 2 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.1s",
    ].join("\n");
    expect(testCounts(cargo)).toEqual({ runner: "cargo", passed: 175, failed: 2, filtered: 4, skipped: 6 });
    expect(testCounts("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 172 filtered out; finished in 0.0s\n")).toEqual({
      runner: "cargo",
      passed: 0,
      failed: 0,
      filtered: 172,
      skipped: 0,
    });
    expect(testCounts("======= 3 passed, 1 failed, 2 skipped, 5 deselected in 0.52s =======")).toEqual({
      runner: "pytest",
      passed: 3,
      failed: 1,
      filtered: 5,
      skipped: 2,
    });
    expect(testCounts("12 passed in 0.10s")).toMatchObject({ runner: "pytest", passed: 12, failed: 0 });
    expect(testCounts("===== 9 deselected in 0.01s =====")).toMatchObject({ runner: "pytest", passed: 0, failed: 0, filtered: 9 });
    expect(testCounts("============ no tests ran in 0.01s ============")).toMatchObject({ runner: "pytest", passed: 0, failed: 0 });
    expect(testCounts(" 12 pass\n 1 skip\n 0 fail\n 30 expect() calls\nRan 13 tests across 1 file. [80.00ms]")).toEqual({
      runner: "bun",
      passed: 12,
      failed: 0,
      filtered: null,
      skipped: 1,
    });
    expect(testCounts("Tests:       2 failed, 10 passed, 12 total")).toMatchObject({ runner: "jest", passed: 10, failed: 2 });
    expect(testCounts("hello")).toBeNull();
  });

  test("a check that ran zero tests is empty and exit 127 is environmental — neither is a pass or a failure", () => {
    const evidence = emptyEvidence();
    recordOutcome(evidence, "mutation", { path: "a.rs" });
    const run = (command: string, output: string, isError: boolean) => {
      const input = { command };
      recordOutcome(evidence, classifyToolResult("bash", input, isError, output), input, { output, isError });
    };
    run("cargo test -p vulpine-protocol no_such_test", "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 172 filtered out; finished in 0.0s", false);
    expect(verifiedVerdict(evidence)).toBe("unverified");
    run("cargo test", "zsh: command not found: cargo\n\nCommand exited with code 127", true);
    expect(verifiedVerdict(evidence)).toBe("unverified");
    let record = evidenceRecord(evidence);
    expect(record).toMatchObject({ checks_passed: 0, checks_failed: 0, checks_empty: 1, checks_environmental: 1, verified: "unverified" });
    expect(record.checks[0]).toMatchObject({
      command: "cargo test -p vulpine-protocol no_such_test",
      exit_code: 0,
      verdict: "empty",
      passed: false,
      fresh: true,
      counts: { runner: "cargo", passed: 0, failed: 0, filtered: 172, skipped: 0 },
    });
    expect(record.checks[1]).toMatchObject({ exit_code: 127, verdict: "environmental", passed: false, counts: null });
    run("cargo test -p vulpine-protocol", "test result: ok. 172 passed; 0 failed; 6 ignored; 0 measured; 0 filtered out; finished in 1.0s", false);
    record = evidenceRecord(evidence);
    expect(record).toMatchObject({ checks_passed: 1, verified: "verified" });
    expect(record.checks[2]).toMatchObject({ exit_code: 0, verdict: "pass", passed: true, counts: { passed: 172 } });
    run("cargo test", "test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\nCommand exited with code 101", true);
    expect(evidenceRecord(evidence).checks[3]).toMatchObject({ exit_code: 101, verdict: "fail", passed: false, counts: { failed: 1 } });
  });

  test("the recorded command is exact but secrets are masked and it is bounded", () => {
    const evidence = emptyEvidence();
    const command = "FOO=1 cargo test --token abc123 -- --nocapture\n  && echo ok";
    recordOutcome(evidence, "check-pass", { command }, { output: "", isError: false });
    const check = evidenceRecord(evidence).checks[0];
    expect(check.command).toBe("FOO=1 cargo test --token *** -- --nocapture\n  && echo ok");
    expect(check.fresh).toBe(true);
    const long = emptyEvidence();
    recordOutcome(long, "check-pass", { command: `cargo test ${"x".repeat(5000)}` });
    expect(evidenceRecord(long).checks[0].command?.length ?? Infinity).toBeLessThanOrEqual(2001);
  });

  test("the handoff ledger's prepare row for this worktree gives the base sha", () => {
    const sha = "a".repeat(40);
    const ledger = [
      JSON.stringify({ action: "prepare", name: "other", path: "/w/vulpine-workbenches/other", branch: "vulpine/other", base: "HEAD" }),
      JSON.stringify({ action: "prepare", name: "lane", path: "/w/vulpine-workbenches/lane", branch: "vulpine/lane", base: "HEAD" }),
      "{torn",
      JSON.stringify({ action: "prepare", name: "lane", path: "/w/vulpine-workbenches/lane", branch: "vulpine/lane", base: sha, base_ref: "HEAD" }),
      JSON.stringify({ action: "remove", name: "lane", path: "/w/vulpine-workbenches/lane" }),
    ].join("\n");
    expect(handoffForCwd(ledger, "/w/vulpine-workbenches/lane")).toEqual({ name: "lane", branch: "vulpine/lane", path: "/w/vulpine-workbenches/lane", base_sha: sha });
    expect(handoffForCwd(ledger, "/w/vulpine-workbenches/lane/src")).toMatchObject({ name: "lane", base_sha: sha });
    expect(handoffForCwd(ledger, "/w/vulpine-workbenches/other")).toEqual({ name: "other", branch: "vulpine/other", path: "/w/vulpine-workbenches/other", base_sha: null });
    expect(handoffForCwd(ledger, "/w/vulpine-workbenches/lanes")).toBeNull();
    expect(handoffForCwd("", "/w")).toBeNull();
  });

  test("the mission slug comes from the mission file, else the handoff, else the pane and start time", () => {
    expect(missionSlug("/s/herdr-missions/fleet-probe-abc123.md", null, "w1_pJ", "2026-09-24T03:04:05.678Z")).toBe("fleet-probe-abc123");
    expect(missionSlug(null, { name: "lane", branch: "vulpine/lane", path: "/w", base_sha: null }, "w1_pJ", "2026-09-24T03:04:05.678Z")).toBe("lane");
    expect(missionSlug(null, null, "w1_pJ", "2026-09-24T03:04:05.678Z")).toBe("w1_pJ-20260924T030405Z");
    expect(missionSlug("/s/../evil name!.md", null, "w1_pJ", "2026-09-24T03:04:05Z")).toBe("evil-name");
  });

  test("git provenance: head sha, dirty flag and the count of changed paths", async () => {
    for (const name of ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"]) delete process.env[name];
    const repo = fixtureDir("vulpine-report-git");
    try {
      const git = gitIn(repo, { ...process.env, GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@t", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@t" });
      git("init", "-q", "-b", "master");
      writeFileSync(path.join(repo, "a.txt"), "one\n");
      git("add", "a.txt");
      git("commit", "-q", "-m", "first");
      const head = git("rev-parse", "HEAD");
      expect(await gitProvenance(repo)).toEqual({ head_sha: head, dirty: false, dirty_paths: 0, git_toplevel: realpathSync(repo) });
      writeFileSync(path.join(repo, "a.txt"), "two\n");
      writeFileSync(path.join(repo, "b.txt"), "new\n");
      expect(await gitProvenance(repo)).toMatchObject({ head_sha: head, dirty: true, dirty_paths: 2 });
      expect(await gitProvenance(path.join(os.tmpdir(), "no-such-dir-vulpine"))).toEqual({ head_sha: null, dirty: null, dirty_paths: null, git_toplevel: null });
    } finally {
      removeFixture(repo);
    }
  });

  test("submit records provenance and appends the report to its mission file as well as the pane file", async () => {
    const home = fixtureDir("vulpine-report-e2e");
    const repo = path.join(home, "vulpine-workbenches", "lane");
    mkdirSync(repo, { recursive: true });
    const env = { ...process.env, GIT_AUTHOR_NAME: "t", GIT_AUTHOR_EMAIL: "t@t", GIT_COMMITTER_NAME: "t", GIT_COMMITTER_EMAIL: "t@t" };
    const git = gitIn(repo, env);
    git("init", "-q", "-b", "master");
    writeFileSync(path.join(repo, "a.txt"), "one\n");
    git("add", "a.txt");
    git("commit", "-q", "-m", "first");
    const head = git("rev-parse", "HEAD");
    const ledger = path.join(home, "handoffs.jsonl");
    writeFileSync(ledger, `${JSON.stringify({ action: "prepare", name: "lane", path: realpathSync(repo), branch: "vulpine/lane", base: head, base_ref: "HEAD" })}\n`);
    const reports = path.join(home, "reports");
    const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "VULPINE_AGENT_REPORT_DIR", "VULPINE_HANDOFFS_LEDGER", "VULPINE_ROOM_FILE", "PATH"] as const;
    const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    const savedCwd = process.cwd();
    const missionArg = `Your mission is in the file ${path.join(home, "herdr-missions", "fleet-probe-abc123.md")} — read it.`;
    process.argv.push(missionArg);
    try {
      Object.assign(process.env, {
        HOME: home,
        HERDR_ENV: "1",
        HERDR_PANE_ID: "w1:pQ",
        VULPINE_AGENT_REPORT_DIR: reports,
        VULPINE_HANDOFFS_LEDGER: ledger,
        VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
      });
      process.chdir(repo);
      const handlers: Record<string, (event: any, ctx?: any) => void> = {};
      let tool: any;
      vulpineReport({ on: (name: string, fn: any) => (handlers[name] = fn), registerTool: (t: any) => (tool = t) });
      handlers.tool_result({ toolName: "edit", input: { path: "a.txt" }, content: [], isError: false });
      writeFileSync(path.join(repo, "a.txt"), "two\n");
      handlers.tool_result({
        toolName: "bash",
        input: { command: "cargo test -p x" },
        content: [{ type: "text", text: "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out" }],
        isError: false,
      });
      const params = { status: "done", summary: "Edited a.txt and ran the tests.", evidence: [{ kind: "tests-run", text: "cargo test -p x" }] };
      const ctx = { model: { id: "gpt-5.6-terra", provider: "openai-codex" } };
      const first = await tool.execute("c1", params, undefined, undefined, ctx);
      expect(first.details.ok).toBe(true);
      await tool.execute("c2", { ...params, summary: "Second report on the same mission." }, undefined, undefined, ctx);
      const latest = JSON.parse(readFileSync(path.join(reports, "w1_pQ.json"), "utf8"));
      expect(latest).toMatchObject({
        seq: 2,
        mission: "fleet-probe-abc123",
        head_sha: head,
        base_sha: head,
        dirty: true,
        dirty_paths: 1,
        agent_kind: "pi",
        provider: "openai-codex",
        model: "gpt-5.6-terra",
        handoff: { name: "lane", branch: "vulpine/lane" },
      });
      expect(latest.run_evidence.checks[0]).toMatchObject({ command: "cargo test -p x", exit_code: 0, verdict: "pass", counts: { passed: 4, filtered: 1 } });
      const byMission = readFileSync(path.join(reports, "by-mission", "fleet-probe-abc123.jsonl"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
      expect(byMission.map((r) => r.seq)).toEqual([1, 2]);
      expect(statSync(path.join(reports, "by-mission", "fleet-probe-abc123.jsonl")).mode & 0o777).toBe(0o600);
      expect(readdirSync(reports).filter((n) => n.endsWith(".json") || n.endsWith(".jsonl")).sort()).toEqual(["w1_pQ.json", "w1_pQ.jsonl"]);
    } finally {
      process.chdir(savedCwd);
      process.argv.splice(process.argv.indexOf(missionArg), 1);
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      removeFixture(home);
    }
  });
});

describe("usage accumulation, max_turns abort, and before_agent_start prompt facts", () => {
  test("usage accumulator counts turns, sums multi-message assistant usage, and classifies metered vs unrated", () => {
    const acc = emptyUsageAccumulator();
    expect(summarizeUsage(acc)).toBeUndefined();
    acc.turns += 1;
    recordMessageUsage(acc, { role: "user", usage: { input: 999 } });
    recordMessageUsage(acc, { role: "assistant", usage: { input: 1200, output: 150, cacheRead: 400, cacheWrite: 50, cost: { total: 0.0125 } } });
    acc.turns += 1;
    recordMessageUsage(acc, { role: "assistant", usage: { input_tokens: 800, output_tokens: 50, cache_read_tokens: 100, cache_write_tokens: 25, cost_usd: 0.0075 } });
    expect(summarizeUsage(acc)).toEqual({
      turns: 2,
      input_tokens: 2000,
      output_tokens: 200,
      cache_read_tokens: 500,
      cache_write_tokens: 75,
      cost_usd: 0.02,
      class: "metered",
    });

    const unrated = emptyUsageAccumulator();
    unrated.turns = 1;
    recordMessageUsage(unrated, { role: "assistant", usage: { input: 500, output: 40 } });
    expect(summarizeUsage(unrated)).toEqual({
      turns: 1,
      input_tokens: 500,
      output_tokens: 40,
      cache_read_tokens: 0,
      cache_write_tokens: 0,
      cost_usd: 0,
      class: "unrated",
    });
  });

  test("submit_task_report stamps accumulated usage and resolved prompt facts onto the report JSON", async () => {
    const home = fixtureDir("vulpine-report-telemetry");
    const reports = path.join(home, "reports");
    const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "VULPINE_AGENT_REPORT_DIR", "VULPINE_ROOM_FILE", "PI_SUBAGENT", "PI_CHILD_SESSION"] as const;
    const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    try {
      Object.assign(process.env, {
        HOME: home,
        HERDR_ENV: "1",
        HERDR_PANE_ID: "w1:pTest",
        VULPINE_AGENT_REPORT_DIR: reports,
        VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
      });
      Reflect.deleteProperty(process.env, "PI_SUBAGENT");
      Reflect.deleteProperty(process.env, "PI_CHILD_SESSION");
      const handlers: Record<string, ((event: any, ctx?: any) => Promise<void> | void)[]> = {};
      let tool: any;
      vulpineReport({
        on: (name: string, fn: any) => {
          handlers[name] = [...(handlers[name] ?? []), fn];
        },
        registerTool: (t: any) => (tool = t),
      });
      const emit = async (name: string, event: any, ctx: any = {}) => {
        for (const fn of handlers[name] ?? []) await fn(event, ctx);
      };
      await emit("before_agent_start", {
        type: "before_agent_start",
        systemPrompt: "x".repeat(250),
        systemPromptOptions: {
          contextFiles: [{ path: "AGENTS.md", content: "rules".repeat(10) }],
          selectedTools: ["read", "bash", "edit"],
          forceSystemPrompt: undefined,
        },
      });
      await emit("turn_start", { type: "turn_start", turnIndex: 0 });
      await emit("message_end", {
        type: "message_end",
        message: { role: "assistant", usage: { input: 300, output: 40, cacheRead: 100, cacheWrite: 0, cost: { total: 0.004 } } },
      });
      await emit("turn_start", { type: "turn_start", turnIndex: 1 });
      await emit("message_end", {
        type: "message_end",
        message: { role: "assistant", usage: { input: 500, output: 60, cacheRead: 200, cacheWrite: 10, cost: { total: 0.006 } } },
      });
      const res = await tool.execute(
        "c1",
        { status: "done", summary: "Finished two turns.", evidence: [{ kind: "tests-run", text: "bun test: 2 pass" }] },
        undefined,
        undefined,
        { model: { provider: "anthropic", id: "claude-sonnet-4" } },
      );
      expect(res.details.ok).toBe(true);
      const written = JSON.parse(readFileSync(path.join(reports, "w1_pTest.json"), "utf8"));
      expect(written.usage).toEqual({
        turns: 2,
        input_tokens: 800,
        output_tokens: 100,
        cache_read_tokens: 300,
        cache_write_tokens: 10,
        cost_usd: 0.01,
        class: "metered",
      });
      expect(written.prompt).toEqual({
        context_files: [{ path: "AGENTS.md", chars: 50 }],
        tools: ["read", "bash", "edit"],
        system_prompt_chars: 250,
        forced: false,
      });
      expect(res.details.usage).toEqual(written.usage);
      expect(res.details.prompt).toEqual(written.prompt);
    } finally {
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      removeFixture(home);
    }
  });

  test("max_turns from goal sidecar aborts synchronously on turn_start and writes incomplete turn budget reached", async () => {
    const home = fixtureDir("vulpine-report-budget");
    const missions = path.join(home, "herdr-missions");
    mkdirSync(missions, { recursive: true });
    const missionFile = path.join(missions, "budget-check.md");
    writeFileSync(missionFile, "# Objective\nstay inside budget\n");
    writeFileSync(
      path.join(missions, "budget-check.goal.json"),
      JSON.stringify({ schema: "herdr.goal/v1", objective: "stay inside budget", acceptance: [], constraints: [], max_turns: 2 }),
    );
    expect(parseMaxTurns(readFileSync(path.join(missions, "budget-check.goal.json"), "utf8"))).toBe(2);
    const reports = path.join(home, "reports");
    const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "VULPINE_AGENT_REPORT_DIR", "VULPINE_ROOM_FILE"] as const;
    const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    const missionArg = `Your mission is in the file ${missionFile} — read it.`;
    process.argv.push(missionArg);
    try {
      Object.assign(process.env, {
        HOME: home,
        HERDR_ENV: "1",
        HERDR_PANE_ID: "w1:pB2",
        VULPINE_AGENT_REPORT_DIR: reports,
        VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
      });
      const handlers: Record<string, ((event: any, ctx?: any) => Promise<void> | void)[]> = {};
      const sent: unknown[] = [];
      let abortedSync = false;
      vulpineReport(
        {
          on: (name: string, fn: any) => {
            handlers[name] = [...(handlers[name] ?? []), fn];
          },
          registerTool: () => {},
          sendMessage: (m: unknown) => sent.push(m),
        },
        { herdrMetadata: null },
      );
      const emit = async (name: string, event: any, ctx: any) => {
        for (const fn of handlers[name] ?? []) await fn(event, ctx);
      };
      const ctx = {
        model: { provider: "openai", id: "gpt-5.5" },
        abort: () => {
          abortedSync = true;
        },
      };
      await emit("turn_start", { type: "turn_start", turnIndex: 0 }, ctx);
      await emit("message_end", { type: "message_end", message: { role: "assistant", usage: { input: 100, output: 20, cost: { total: 0.002 } } } }, ctx);
      await emit("turn_start", { type: "turn_start", turnIndex: 1 }, ctx);
      await emit("message_end", { type: "message_end", message: { role: "assistant", usage: { input: 200, output: 30, cost: { total: 0.003 } } } }, ctx);
      expect(abortedSync).toBe(false);

      const pendingTurn = Promise.all((handlers.turn_start ?? []).map((fn) => fn({ type: "turn_start", turnIndex: 2 }, ctx)));
      expect(abortedSync).toBe(true);
      await pendingTurn;

      await emit("agent_end", { messages: [{ role: "assistant", stopReason: "aborted" }] }, ctx);
      await emit("agent_settled", {}, ctx);
      expect(sent).toEqual([]);

      const written = JSON.parse(readFileSync(path.join(reports, "w1_pB2.json"), "utf8"));
      expect(written).toMatchObject({
        status: "incomplete",
        summary: "turn budget reached",
        blocked_on: "turn_budget_reached",
        usage: {
          turns: 2,
          input_tokens: 300,
          output_tokens: 50,
          cache_read_tokens: 0,
          cache_write_tokens: 0,
          cost_usd: 0.005,
          class: "metered",
        },
      });
    } finally {
      process.argv.splice(process.argv.indexOf(missionArg), 1);
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      removeFixture(home);
    }
  });

  test("before_agent_start skips capturing prompt facts when PI_SUBAGENT or PI_CHILD_SESSION is set", async () => {
    expect(isSubagentEnv({ PI_SUBAGENT: "true" })).toBe(true);
    expect(isSubagentEnv({ PI_CHILD_SESSION: "child-1" })).toBe(true);
    expect(isSubagentEnv({})).toBe(false);
    expect(
      extractPromptFacts({
        systemPrompt: "forced prompt",
        systemPromptOptions: { contextFiles: [{ path: "CLAUDE.md", content: "abc" }], selectedTools: ["read"], forceSystemPrompt: "forced prompt" },
      }),
    ).toEqual({
      context_files: [{ path: "CLAUDE.md", chars: 3 }],
      tools: ["read"],
      system_prompt_chars: 13,
      forced: true,
    });

    const home = fixtureDir("vulpine-report-subagent");
    const reports = path.join(home, "reports");
    const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "VULPINE_AGENT_REPORT_DIR", "VULPINE_ROOM_FILE", "PI_SUBAGENT", "PI_CHILD_SESSION"] as const;
    const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    try {
      Object.assign(process.env, {
        HOME: home,
        HERDR_ENV: "1",
        HERDR_PANE_ID: "w1:pS1",
        VULPINE_AGENT_REPORT_DIR: reports,
        VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
        PI_SUBAGENT: "true",
      });
      const handlers: Record<string, ((event: any, ctx?: any) => Promise<void> | void)[]> = {};
      let tool: any;
      vulpineReport({
        on: (name: string, fn: any) => {
          handlers[name] = [...(handlers[name] ?? []), fn];
        },
        registerTool: (t: any) => (tool = t),
      });
      for (const fn of handlers.before_agent_start ?? []) {
        await fn({ systemPrompt: "subagent", systemPromptOptions: { contextFiles: [{ path: "AGENTS.md", content: "x" }], selectedTools: ["read"] } });
      }
      await tool.execute("c1", { status: "done", summary: "Subagent finished.", evidence: [{ kind: "tests-run", text: "ok" }] }, undefined, undefined, {});
      const written = JSON.parse(readFileSync(path.join(reports, "w1_pS1.json"), "utf8"));
      expect("prompt" in written).toBe(false);
    } finally {
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      removeFixture(home);
    }
  });
});
