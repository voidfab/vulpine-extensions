import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import vulpineReport, { MAX_REPORT_REMINDERS, modelErrorClass, REPORT_REMINDER, settleAction, type TurnEnd, turnEnd, turnTokenArgs } from "./index.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const assistant = (stopReason: string, extra: JsonRecord = {}) => ({ role: "assistant", content: [{ type: "text", text: "…" }], stopReason, ...extra });

describe("turnEnd: the last assistant message's stopReason", () => {
  test.each([
    ["stop", "succeeded"],
    ["length", "truncated"],
    ["aborted", "canceled"],
    ["toolUse", "canceled"],
  ])("%s is %s", (stop, outcome) => {
    expect(turnEnd([{ role: "user", content: "go" }, assistant(stop)]).outcome).toBe(/* SAFETY: test fixture narrows runtime value to asserted type */ outcome as TurnEnd["outcome"]);
  });

  test("an error is failed with its class and one-line message; an abort error is canceled; none is none", () => {
    expect(turnEnd([assistant("error", { errorMessage: "Connection error.\n  retry later" })])).toEqual({ outcome: "failed", stop_reason: "error", error_class: "network", error: "Connection error. retry later" });
    expect(turnEnd([assistant("error", { errorMessage: "Request was aborted." })]).outcome).toBe("canceled");
    expect(turnEnd([{ role: "user", content: "go" }])).toMatchObject({ outcome: "none" });
    expect(turnEnd("junk")).toMatchObject({ outcome: "none" });
    const fakeKey = ["sk", "proj", "abcdef0123456789abcdef012345"].join("-");
    expect(turnEnd([assistant("error", { errorMessage: `\x1b[31m401 Unauthorized\x1b[0m\x00 api_key=${fakeKey}` })])).toEqual({
      outcome: "failed",
      stop_reason: "error",
      error_class: "auth",
      error: "401 Unauthorized api_key=***",
    });
  });

  test("modelErrorClass reads the diagnostics' code before the prose (research-loop's order)", () => {
    expect(modelErrorClass({ errorMessage: "401 Unauthorized: invalid x-api-key" })).toBe("auth");
    expect(modelErrorClass({ errorMessage: "429 You exceeded your current quota, check your plan and billing" })).toBe("quota");
    expect(modelErrorClass({ errorMessage: "429 rate limit reached" })).toBe("network");
    expect(modelErrorClass({ errorMessage: "529 overloaded_error" })).toBe("network");
    expect(modelErrorClass({ errorMessage: "fetch failed" })).toBe("network");
    expect(modelErrorClass({ errorMessage: "prompt is too long: 210000 tokens" })).toBe("context");
    expect(modelErrorClass({ errorMessage: "something odd", diagnostics: [{ error: { code: "insufficient_quota" } }] })).toBe("quota");
    expect(modelErrorClass({ errorMessage: "something odd" })).toBe("other");
  });
});

describe("turnTokenArgs: herdr pane report-metadata", () => {
  test("the tokens, a cleared error on a clean turn, the fence, the pane last", () => {
    const args = turnTokenArgs("w1:p2", { turn: 2, outcome: "failed", atMs: 1_760_000_000_999, errorClass: "network", fence: { nonce: "f-0123456789abcdef", attempt: 1 } }, 7);
    expect(args).toEqual([
      "pane", "report-metadata", "--source", "vulpine-report", "--seq", "7",
      "--token", "vulpine_turn=2", "--token", "vulpine_turn_outcome=failed", "--token", "vulpine_turn_at=1760000000",
      "--token", "vulpine_turn_error=network", "--token", "vulpine_fence=f-0123456789abcdef", "w1:p2",
    ]);
    expect(turnTokenArgs("w1:p2", { turn: 1, outcome: "succeeded", atMs: 0, errorClass: null, fence: null }, 1)).toContain("--clear-token");
    for (const a of args.filter((x) => x.includes("="))) expect(Buffer.byteLength(a.split("=")[0])).toBeLessThanOrEqual(32);
  });
});

describe("settleAction: reminder, then the typed closure; a failed turn closes at once", () => {
  const end = (outcome: TurnEnd["outcome"], extra: Partial<TurnEnd> = {}): TurnEnd => ({ outcome, stop_reason: null, error_class: null, error: null, ...extra });
  const base = { mission: true, reported: false, closed: false, reminders: 0, model: "gpt-5.5" };
  test("a clean settle reminds MAX_REPORT_REMINDERS times, then closes no_report_after_reminder", () => {
    expect(MAX_REPORT_REMINDERS).toBe(1);
    expect(settleAction({ ...base, end: end("succeeded") })).toEqual({ kind: "remind" });
    expect(settleAction({ ...base, end: end("truncated"), reminders: 1 })).toMatchObject({ kind: "close", params: { status: "incomplete", blocked_on: "no_report_after_reminder" } });
  });
  test("a failed settle closes model_error:<class> (model) at once, with the error as a note", () => {
    expect(settleAction({ ...base, end: end("failed", { error_class: "quota", error: "429 quota" }) })).toEqual({
      kind: "close",
      params: { status: "incomplete", summary: "The model call failed (quota) and the turn ended with no report.", blocked_on: "model_error:quota (gpt-5.5)", evidence: [{ kind: "manual-notes", text: "last error: 429 quota" }] },
    });
  });
  test("no mission, a report already, a closed mission, a canceled or empty turn: nothing", () => {
    expect(settleAction({ ...base, mission: false, end: end("failed") })).toEqual({ kind: "none" });
    expect(settleAction({ ...base, reported: true, end: end("succeeded") })).toEqual({ kind: "none" });
    expect(settleAction({ ...base, closed: true, end: end("succeeded"), reminders: 1 })).toEqual({ kind: "none" });
    expect(settleAction({ ...base, end: end("canceled") })).toEqual({ kind: "none" });
    expect(settleAction({ ...base, end: end("none") })).toEqual({ kind: "none" });
  });
});

describe("the extension in a mission pane (a fake pi)", () => {
  let home = "";
  let saved: Record<string, string | undefined> = {};
  let missionArg = "";
  const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "HERDR_BIN_PATH", "VULPINE_AGENT_REPORT_DIR", "VULPINE_HANDOFFS_LEDGER", "VULPINE_ROOM_FILE", "PATH"] as const;
  beforeEach(() => {
    home = fixtureDir("bd14-turn");
    saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    const missions = path.join(home, "herdr-missions");
    mkdirSync(missions, { recursive: true });
    const missionFile = path.join(missions, "proving-export-abc.md");
    writeFileSync(missionFile, "Report fence: f-0123456789abcdef attempt 1\n# Objective\nexport the proving set\n");
    missionArg = `Your mission is in the file ${missionFile} — read it.`;
    process.argv.push(missionArg);
    Object.assign(process.env, {
      HOME: home,
      HERDR_ENV: "1",
      HERDR_PANE_ID: "w1:pT",
      VULPINE_AGENT_REPORT_DIR: path.join(home, "reports"),
      VULPINE_HANDOFFS_LEDGER: path.join(home, "handoffs.jsonl"),
      VULPINE_ROOM_FILE: path.join(home, "room.jsonl"),
    });
    delete process.env.HERDR_BIN_PATH;
  });
  afterEach(() => {
    process.argv.splice(process.argv.indexOf(missionArg), 1);
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
    removeFixture(home);
  });

  function load(opts: { tokens?: string[][] | null; noSendMessage?: boolean; resumes?: number } = {}) {
    const handlers = new Map<string, ((event: any, ctx: any) => unknown)[]>();
    const sent: unknown[] = [];
    let tool: any;
    const pi: any = {
      on: (name: string, fn: any) => handlers.set(name, [...(handlers.get(name) ?? []), fn]),
      registerTool: (t: any) => (tool = t),
      ...(opts.noSendMessage ? { sendUserMessage: (text: string, o: unknown) => sent.push({ text, o }) } : { sendMessage: (m: unknown, o: unknown) => sent.push({ m, o }) }),
    };
    const tokens = opts.tokens === null ? null : (opts.tokens ?? []);
    vulpineReport(pi, { herdrMetadata: tokens === null ? null : async (args) => void tokens.push(args), ...(opts.resumes === undefined ? {} : { maxTransientResumes: opts.resumes }) });
    const emit = async (name: string, event: any = {}) => {
      for (const fn of handlers.get(name) ?? []) await fn({ type: name, ...event }, { model: { provider: "openai", id: "gpt-5.5" } });
    };
    const latest = () => {
      try {
        return JSON.parse(readFileSync(path.join(home, "reports", "w1_pT.json"), "utf8"));
      } catch {
        return null;
      }
    };
    return { emit, sent, tool: () => tool, latest };
  }

  test("a failed turn: running then failed tokens (with the fence), and an incomplete model_error report at once", async () => {
    const tokens: string[][] = [];
    const { emit, sent, latest } = load({ tokens, resumes: 0 });
    await emit("agent_start");
    await emit("agent_end", { messages: [assistant("error", { errorMessage: "Connection error." })] });
    expect(latest()).toBeNull(); // pi may still retry: nothing is decided before the settle
    await emit("agent_settled");
    expect(tokens.map((a) => a.find((x) => x.startsWith("vulpine_turn_outcome=")))).toEqual(["vulpine_turn_outcome=running", "vulpine_turn_outcome=failed"]);
    expect(tokens[1]).toContain("vulpine_turn_error=network");
    expect(tokens[1]).toContain("vulpine_fence=f-0123456789abcdef");
    expect(tokens[1].at(-1)).toBe("w1:pT");
    expect(Number(tokens[1][5])).toBeGreaterThan(Number(tokens[0][5]));
    expect(latest()).toMatchObject({ status: "incomplete", blocked_on: "model_error:network (gpt-5.5)", fence: { nonce: "f-0123456789abcdef", attempt: 1 } });
    expect(sent).toEqual([]);
  });

  test("a forgetful pane: one reminder turn, then incomplete no_report_after_reminder", async () => {
    const { emit, sent, latest } = load();
    await emit("agent_start");
    await emit("agent_end", { messages: [assistant("stop")] });
    await emit("agent_settled");
    expect(sent).toEqual([{ m: { customType: "vulpine-report-reminder", content: REPORT_REMINDER, display: true }, o: { triggerTurn: true, deliverAs: "followUp" } }]);
    expect(latest()).toBeNull();
    await emit("agent_start");
    await emit("agent_end", { messages: [assistant("stop")] });
    await emit("agent_settled");
    expect(sent.length).toBe(1);
    expect(latest()).toMatchObject({ status: "incomplete", blocked_on: "no_report_after_reminder", seq: 1 });
    await emit("agent_start");
    await emit("agent_end", { messages: [assistant("stop")] });
    await emit("agent_settled");
    expect(latest()).toMatchObject({ seq: 1 }); // closed once, never again
  });

  test("a pane that reported gets no reminder and no closure", async () => {
    const reported = load();
    await reported.emit("agent_start");
    await reported.tool().execute("c1", { status: "done", summary: "Did it.", evidence: [{ kind: "tests-run", text: "bun test" }] }, undefined, undefined, {});
    await reported.emit("agent_end", { messages: [assistant("stop")] });
    await reported.emit("agent_settled");
    expect(reported.sent).toEqual([]);
    expect(reported.latest()).toMatchObject({ status: "done", seq: 1 });
  });

  test("sendUserMessage fallback, and no token writer (no HERDR_BIN_PATH) stamps nothing and still closes", async () => {
    const { emit, sent } = load({ tokens: null, noSendMessage: true });
    await emit("agent_start");
    await emit("agent_end", { messages: [assistant("length")] });
    await emit("agent_settled");
    expect(sent).toEqual([{ text: REPORT_REMINDER, o: { deliverAs: "followUp" } }]);
  });

  test("agent_settled with aborted:true stamps canceled and sends no reminder or closure", async () => {
    const tokens: string[][] = [];
    const { emit, sent, latest } = load({ tokens });
    await emit("agent_start");
    await emit("agent_end", { messages: [] });
    await emit("agent_settled", { aborted: true });
    expect(tokens.map((a) => a.find((x) => x.startsWith("vulpine_turn_outcome=")))).toEqual(["vulpine_turn_outcome=running", "vulpine_turn_outcome=canceled"]);
    expect(tokens[1]).toContain("--clear-token");
    expect(sent).toEqual([]);
    expect(latest()).toBeNull();
  });

  test("stamp keeps tokenSeq monotonic and finite when Date.now() returns NaN", async () => {
    const tokens: string[][] = [];
    const { emit } = load({ tokens });
    const origDateNow = Date.now;
    Date.now = () => Number.NaN;
    try {
      await emit("agent_start");
      await emit("agent_start");
      expect(tokens.length).toBe(2);
      const seq1 = Number(tokens[0]![tokens[0]!.indexOf("--seq") + 1]);
      const seq2 = Number(tokens[1]![tokens[1]!.indexOf("--seq") + 1]);
      expect(seq1).toBe(1);
      expect(seq2).toBe(2);
      expect(tokens[0]).toContain("vulpine_turn_at=0");
    } finally {
      Date.now = origDateNow;
    }
  });
});

describe("no mission pointer: an interactive session in a pane", () => {
  test("registers the tool and no turn handlers", () => {
    const names = ["HERDR_ENV", "HERDR_PANE_ID", "PATH"] as const;
    const saved = Object.fromEntries(names.map((k) => [k, process.env[k]]));
    Object.assign(process.env, { HERDR_ENV: "1", HERDR_PANE_ID: "w1:pU" });
    try {
      const events: string[] = [];
      vulpineReport({ on: (name: string) => events.push(name), registerTool: () => {} }, { herdrMetadata: async () => {} });
      expect(events).not.toContain("agent_settled");
      expect(events).not.toContain("agent_end");
    } finally {
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
    }
  });
});
