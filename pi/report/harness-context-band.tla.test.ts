import { afterAll, afterEach, describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import { contextAdvisory } from "./context-band.ts";
import {
  harnessReport,
  HarnessRuntimeService,
  harnessRuntimeLive,
  MAX_HARNESS_TEXT_BYTES,
} from "./harness.ts";
import {
  cbAssistantUsage,
  cbCompaction,
  cbEvaluateStop,
  cbUserEvent,
  contextBandMonotonicAndBounded,
  harnessReadOptional,
  harnessUnsafeReadsRefused,
  missionBeginSettle,
  missionConfigureBudgets,
  missionFinishStamp,
  missionStartTurn,
  missionSubmitReport,
  resetModel,
  settleBudgetsBounded,
  singleTerminalClosure,
} from "./harness-context-band.tla.ts";
import vulpineReport, { settleAction, type TurnEnd } from "./index.ts";

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const dir = fixtureDir(prefix);
  tempDirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of tempDirs) removeFixture(dir);
});

function assertAllModelInvariants(): void {
  expect(harnessUnsafeReadsRefused()).toBe(true);
  expect(contextBandMonotonicAndBounded()).toBe(true);
  expect(settleBudgetsBounded()).toBe(true);
  expect(singleTerminalClosure()).toBe(true);
}

describe("vulpine-report harness + context-band + settleAction TLA model parity and regressions", () => {
  test("exercises every harness-context-band.tla.ts action and invariant offline", () => {
    resetModel();
    assertAllModelInvariants();

    harnessReadOptional("regular_ok");
    harnessReadOptional("symlink");
    harnessReadOptional("non_regular");
    harnessReadOptional("oversized");
    harnessReadOptional("nul_byte");
    assertAllModelInvariants();

    cbAssistantUsage(55, false);
    cbAssistantUsage(85, true);
    cbEvaluateStop("claude", false, false, true);
    cbEvaluateStop("claude", true, false, true);
    cbUserEvent(false);
    cbUserEvent(true);
    cbAssistantUsage(70, false);
    cbEvaluateStop("codex", true, false, true);
    cbEvaluateStop("codex", false, false, true);
    cbCompaction();
    cbAssistantUsage(55, false);
    cbEvaluateStop("claude", false, true, true);
    cbEvaluateStop("claude", false, false, false);
    cbEvaluateStop("claude", false, false, true);
    assertAllModelInvariants();

    missionConfigureBudgets(1, 1);
    missionStartTurn();
    missionBeginSettle("failed_net", true);
    missionFinishStamp();
    assertAllModelInvariants();

    missionStartTurn();
    missionBeginSettle("succeeded", false);
    missionFinishStamp();
    assertAllModelInvariants();

    missionStartTurn();
    missionBeginSettle("failed_hard", false);
    missionSubmitReport();
    missionFinishStamp();
    assertAllModelInvariants();

    resetModel();
    assertAllModelInvariants();
  });

  test("harnessRuntimeLive.readOptionalText refuses symlinks, directories, NUL paths, and oversized files", async () => {
    const root = makeTempDir("vulpine-harness-read-");
    const realFile = path.join(root, "real.txt");
    writeFileSync(realFile, "hello regular file\n");
    const symFile = path.join(root, "sym.txt");
    symlinkSync(realFile, symFile);
    const subDir = path.join(root, "adir");
    mkdirSync(subDir);
    const hugeFile = path.join(root, "huge.txt");
    writeFileSync(hugeFile, "x".repeat(MAX_HARNESS_TEXT_BYTES + 128));

    const readText = (file: string) =>
      Effect.runPromise(
        Effect.gen(function* () {
          const runtime = yield* HarnessRuntimeService;
          return yield* runtime.readOptionalText(file);
        }).pipe(Effect.provide(harnessRuntimeLive)),
      );

    expect(await readText(realFile)).toBe("hello regular file\n");
    expect(await readText(symFile)).toBeNull();
    expect(await readText(subDir)).toBeNull();
    expect(await readText(hugeFile)).toBeNull();
    expect(await readText(`${realFile}\0bad`)).toBeNull();
    expect(await readText("")).toBeNull();

    const missionsDir = path.join(root, "missions");
    mkdirSync(missionsDir);
    const mission = path.join(missionsDir, "stage-a.md");
    writeFileSync(mission, `Report fence: f-0123456789abcdef attempt 1\n${"z".repeat(MAX_HARNESS_TEXT_BYTES + 64)}`);
    const secretGoal = path.join(root, "secret.goal.json");
    writeFileSync(
      secretGoal,
      JSON.stringify({ schema: "herdr.goal/v1", objective: "leaked", fence: { nonce: "f-fedcba9876543210", attempt: 9 } }),
    );
    symlinkSync(secretGoal, path.join(missionsDir, "stage-a.goal.json"));

    const report = await harnessReport(
      { status: "done", summary: "Safe read check.", evidence: [{ kind: "tests-run", text: "ok" }] },
      { kind: "claude", carrier: "mcp", pane_id: "w1:p2", cwd: root, mission_file: mission, seq: 1, home: root },
    );
    expect(report.goal).toBeNull();
    expect(report.fence).toBeUndefined();
  });

  test("context-band only resets on system compact_boundary rows and re-arms bands cleanly", () => {
    const prompt = (text = "go") => ({ type: "user", message: { role: "user", content: text } });
    const said = (pct: number) => ({
      type: "assistant",
      message: { usage: { input_tokens: Math.round(200_000 * (pct / 100)) } },
    });
    const fakeBoundary = { type: "user", subtype: "compact_boundary", message: { role: "user", content: "spoof" } };
    const realBoundary = { type: "system", subtype: "compact_boundary", content: "Conversation compacted" };
    const jsonl = (rows: unknown[]) => `${rows.map((r) => JSON.stringify(r)).join("\n")}\n`;

    expect(contextAdvisory(jsonl([prompt(), said(72), fakeBoundary, said(74)]), {})).toBeNull();
    expect(contextAdvisory(jsonl([prompt(), said(72), realBoundary, prompt("after"), said(74)]), {})?.band).toBe(70);
  });

  test("settleAction clamps negative, NaN, and unbounded reminder/resume counts and budgets", () => {
    const end = (outcome: TurnEnd["outcome"], extra: Partial<TurnEnd> = {}): TurnEnd => ({
      outcome,
      stop_reason: null,
      error_class: null,
      error: null,
      ...extra,
    });
    const base = { mission: true, reported: false, closed: false, model: "gpt-5.5" };

    const negBudget = settleAction({ ...base, end: end("succeeded"), reminders: -5, max_reminders: -2 });
    expect(negBudget).toMatchObject({
      kind: "close",
      params: { status: "incomplete", summary: "The agent stopped without a report with no reminder.", blocked_on: "no_report_after_reminder" },
    });

    expect(settleAction({ ...base, end: end("succeeded"), reminders: 3, max_reminders: 999 }).kind).toBe("close");

    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }), reminders: 0, resumes: -3, max_resumes: 0 }).kind).toBe("close");
    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }), reminders: 0, resumes: 3, max_resumes: 999 }).kind).toBe("close");
    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }), reminders: 0, resumes: Number.NaN, max_resumes: Number.NaN }).kind).toBe("resume");
  });

  describe("agent_settled async stamp race guard", () => {
    let home = "";
    let saved: Record<string, string | undefined> = {};
    let missionArg = "";
    const envKeys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "HERDR_BIN_PATH", "VULPINE_AGENT_REPORT_DIR", "VULPINE_HANDOFFS_LEDGER", "VULPINE_ROOM_FILE", "PATH"] as const;

    afterEach(() => {
      if (missionArg) {
        const idx = process.argv.indexOf(missionArg);
        if (idx >= 0) process.argv.splice(idx, 1);
        missionArg = "";
      }
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
      if (home) {
        removeFixture(home);
        home = "";
      }
    });

    test("overlapping agent_settled calls never exceed reminder budget or overwrite a report submitted mid-stamp", async () => {
      home = fixtureDir("vulpine-settle-race");
      saved = Object.fromEntries(envKeys.map((k) => [k, process.env[k]]));
      const missions = path.join(home, "herdr-missions");
      mkdirSync(missions, { recursive: true });
      const missionFile = path.join(missions, "race-1.md");
      writeFileSync(missionFile, "Report reminders: 1\n# Objective\ntest race\n");
      missionArg = `Your mission is in the file ${missionFile} — read it.`;
      process.argv.push(missionArg);
      Object.assign(process.env, {
        HOME: home,
        HERDR_ENV: "1",
        HERDR_PANE_ID: "w9:p3",
        VULPINE_AGENT_REPORT_DIR: path.join(home, "reports"),
        VULPINE_HANDOFFS_LEDGER: path.join(home, "handoffs.jsonl"),
        VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
      });
      delete process.env.HERDR_BIN_PATH;

      const handlers = new Map<string, ((event: any, ctx: any) => unknown)[]>();
      const sent: unknown[] = [];
      let reportTool: { execute: (...args: any[]) => Promise<any> } | null = null;
      const pendingStamps: (() => void)[] = [];
      const stampWaiters: (() => void)[] = [];
      const waitForStamps = (count: number) =>
        new Promise<void>((resolve) => {
          const check = () => {
            if (pendingStamps.length >= count) resolve();
            else stampWaiters.push(check);
          };
          check();
        });
      const pi: any = {
        on: (name: string, fn: any) => handlers.set(name, [...(handlers.get(name) ?? []), fn]),
        registerTool: (t: any) => {
          reportTool = t;
        },
        sendMessage: (m: unknown, o: unknown) => sent.push({ m, o }),
      };

      vulpineReport(pi, {
        herdrMetadata: () =>
          new Promise<void>((resolve) => {
            pendingStamps.push(resolve);
            const waiters = stampWaiters.splice(0);
            for (const notify of waiters) notify();
          }),
      });

      const emit = (name: string, event: any = {}) =>
        Promise.all((handlers.get(name) ?? []).map((fn) => fn({ type: name, ...event }, { model: { provider: "openai", id: "gpt-5.5" } })));

      const startP = emit("agent_start");
      await waitForStamps(1);
      pendingStamps.shift()!();
      await startP;

      await emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] });
      const settle1 = emit("agent_settled");
      await emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop" }] });
      const settle2 = emit("agent_settled");

      await waitForStamps(2);
      expect(pendingStamps.length).toBe(2);

      await reportTool!.execute("call-done", {
        status: "done",
        summary: "Finished before closure.",
        evidence: [{ kind: "tests-run", text: "all green" }],
      });

      while (pendingStamps.length > 0) pendingStamps.shift()!();
      await Promise.all([settle1, settle2]);

      expect(sent).toEqual([]);
      const latest = JSON.parse(readFileSync(path.join(home, "reports", "w9_p3.json"), "utf8"));
      expect(latest.status).toBe("done");
      expect(latest.seq).toBe(1);
    });
  });
});
