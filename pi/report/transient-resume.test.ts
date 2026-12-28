import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import vulpineReport, { MAX_TRANSIENT_RESUMES, settleAction, TRANSIENT_RESUME_MS, TRANSIENT_RESUME_TEXT, type TurnEnd } from "./index.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const assistant = (stopReason: string, extra: JsonRecord = {}) => ({ role: "assistant", content: [{ type: "text", text: "…" }], stopReason, ...extra });
const end = (outcome: TurnEnd["outcome"], extra: Partial<TurnEnd> = {}): TurnEnd => ({ outcome, stop_reason: null, error_class: null, error: null, ...extra });
const base = { mission: true, reported: false, closed: false, reminders: 0, model: "gpt-5.5" };

describe("settleAction: one resume after a transient error", () => {
  test("network: resume once, then close naming the resume", () => {
    expect(MAX_TRANSIENT_RESUMES).toBe(1);
    expect(TRANSIENT_RESUME_MS).toBe(120_000);
    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }) })).toEqual({ kind: "resume" });
    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }), resumes: 1 })).toMatchObject({
      kind: "close",
      params: { blocked_on: "model_error:network (gpt-5.5)", summary: "The model call failed (network) and the turn ended with no report (after one resume)." },
    });
    expect(settleAction({ ...base, end: end("failed", { error_class: "network" }), max_resumes: 0 })).toMatchObject({ kind: "close" });
  });

  test("quota, auth, context and other never resume", () => {
    for (const cls of ["quota", "auth", "context", "other"] as const) {
      expect(settleAction({ ...base, end: end("failed", { error_class: cls }) })).toMatchObject({ kind: "close", params: { blocked_on: `model_error:${cls} (gpt-5.5)` } });
    }
  });
});

describe("the extension: resume, stamp running, then close", () => {
  let home = "";
  let saved: Record<string, string | undefined> = {};
  let missionArg = "";
  const keys = ["HOME", "HERDR_ENV", "HERDR_PANE_ID", "HERDR_BIN_PATH", "VULPINE_AGENT_REPORT_DIR", "VULPINE_HANDOFFS_LEDGER", "VULPINE_ROOM_FILE", "PATH"] as const;
  beforeEach(() => {
    home = fixtureDir("bh6-resume");
    saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]));
    const missions = path.join(home, "herdr-missions");
    mkdirSync(missions, { recursive: true });
    const missionFile = path.join(missions, "resume-abc.md");
    writeFileSync(missionFile, "# Objective\nexport the proving set\n");
    missionArg = `Your mission is in the file ${missionFile} — read it.`;
    process.argv.push(missionArg);
    Object.assign(process.env, {
      HOME: home,
      HERDR_ENV: "1",
      HERDR_PANE_ID: "w1:pR",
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

  function load() {
    const handlers = new Map<string, ((event: any, ctx: any) => unknown)[]>();
    const sent: any[] = [];
    const timers: (() => void)[] = [];
    const tokens: string[][] = [];
    const pi: any = {
      on: (name: string, fn: any) => handlers.set(name, [...(handlers.get(name) ?? []), fn]),
      registerTool: () => {},
      sendMessage: (m: unknown, o: unknown) => sent.push({ m, o }),
    };
    vulpineReport(pi, { herdrMetadata: async (args) => void tokens.push(args), scheduleResume: (run) => void timers.push(run) });
    const emit = async (name: string, event: any = {}) => {
      for (const fn of handlers.get(name) ?? []) await fn({ type: name, ...event }, { model: { provider: "openai", id: "gpt-5.5" } });
    };
    const latest = () => {
      try {
        return JSON.parse(readFileSync(path.join(home, "reports", "w1_pR.json"), "utf8"));
      } catch {
        return null;
      }
    };
    const outcomes = () => tokens.map((a) => a.find((x) => x.startsWith("vulpine_turn_outcome=")));
    const failTurn = async () => {
      await emit("agent_start");
      await emit("agent_end", { messages: [assistant("error", { errorMessage: "Connection error." })] });
      await emit("agent_settled");
    };
    return { emit, sent, timers, latest, outcomes, failTurn };
  }

  test("a connection error: `running` stamped, no report, one resume when the timer fires; the second failure closes", async () => {
    const t = load();
    await t.failTurn();
    expect(t.outcomes()).toEqual(["vulpine_turn_outcome=running", "vulpine_turn_outcome=running"]);
    expect(t.latest()).toBeNull();
    expect(t.timers).toHaveLength(1);
    expect(t.sent).toEqual([]);
    t.timers[0]();
    expect(t.sent).toEqual([{ m: { customType: "vulpine-report-resume", content: TRANSIENT_RESUME_TEXT, display: true }, o: { triggerTurn: true, deliverAs: "followUp" } }]);
    await t.failTurn();
    expect(t.outcomes().at(-1)).toBe("vulpine_turn_outcome=failed");
    expect(t.timers).toHaveLength(1);
    expect(t.latest()).toMatchObject({ status: "incomplete", blocked_on: "model_error:network (gpt-5.5)", summary: "The model call failed (network) and the turn ended with no report (after one resume)." });
  });

  test("a turn that started before the timer fired (the operator typed) is the resume: nothing is sent", async () => {
    const t = load();
    await t.failTurn();
    await t.emit("agent_start");
    t.timers[0]();
    expect(t.sent).toEqual([]);
  });

  test("a quota error closes at once with no resume", async () => {
    const t = load();
    await t.emit("agent_start");
    await t.emit("agent_end", { messages: [assistant("error", { errorMessage: "429 You exceeded your current quota" })] });
    await t.emit("agent_settled");
    expect(t.timers).toEqual([]);
    expect(t.latest()).toMatchObject({ blocked_on: "model_error:quota (gpt-5.5)" });
  });
});
