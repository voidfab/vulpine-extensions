import { afterAll, describe, expect, test } from "bun:test";
import * as Schema from "effect/Schema";
import { mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { PassThrough, Writable } from "node:stream";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import { createServer, handleMcpMessage, MAX_MCP_LINE_BYTES, serve } from "./mcp.ts";
import {
  judgeStop,
  MAX_STOP_BLOCKS,
  MAX_STOP_STDIN_BYTES,
  MAX_STOP_TEXT_BYTES,
  stopBlockBudget,
  type StopDeps,
} from "./stop-hook.ts";
import {
  mcpCloseStream,
  mcpEnqueueSubmit,
  mcpFinishSubmit,
  mcpFrameBufferBounded,
  mcpPushChunk,
  mcpSerializedSubmitAndProtocolSafety,
  reportedImpliesPositiveSeq,
  resetHarness,
  startNewMission,
  stopBlockCountBounded,
  stopEvaluate,
  stopLoopGuardAndUnsafeFileSafety,
  stopSkipGate,
} from "./report-stop-mcp.tla.ts";

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const dir = fixtureDir(prefix);
  tempDirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of tempDirs) removeFixture(dir);
});

const McpAnswerSchema = Schema.Struct({
  id: Schema.NullOr(Schema.Union([Schema.Number, Schema.String])),
  error: Schema.optionalKey(Schema.Struct({ code: Schema.Number, message: Schema.String })),
});

const SavedReportSummarySchema = Schema.Struct({
  summary: Schema.String,
  seq: Schema.Number,
});

const decodeMcpAnswer = Schema.decodeUnknownSync(McpAnswerSchema);
const decodeSavedReport = Schema.decodeUnknownSync(SavedReportSummarySchema);

function assertAllReportInvariants(): void {
  expect(stopBlockCountBounded()).toBe(true);
  expect(stopLoopGuardAndUnsafeFileSafety()).toBe(true);
  expect(reportedImpliesPositiveSeq()).toBe(true);
  expect(mcpFrameBufferBounded()).toBe(true);
  expect(mcpSerializedSubmitAndProtocolSafety()).toBe(true);
}

describe("vulpine-report stop-hook + MCP TLA model parity and safety regressions", () => {
  test("exercises every report-stop-mcp.tla.ts action and invariant offline", () => {
    resetHarness();
    assertAllReportInvariants();

    stopSkipGate(true, true);
    stopSkipGate(false, false);
    assertAllReportInvariants();

    stopEvaluate("none", false, "none", "default", false);
    stopEvaluate("transcript", false, "refused", "unsafe", true);
    assertAllReportInvariants();
    stopEvaluate("env", false, "none", "default", false);
    assertAllReportInvariants();
    stopEvaluate("argv", true, "none", "capOne", false);
    assertAllReportInvariants();
    stopEvaluate("transcript", false, "none", "default", false);
    assertAllReportInvariants();

    startNewMission();
    stopEvaluate("env", false, "valid", "cap0", false);
    assertAllReportInvariants();

    startNewMission();
    mcpPushChunk("small", false, "init");
    mcpPushChunk("utf8_split", true, "init");
    assertAllReportInvariants();
    mcpPushChunk("oversize", false, "call_ok");
    mcpPushChunk("small", false, "call_ok");
    mcpPushChunk("small", true, "call_ok");
    assertAllReportInvariants();
    mcpPushChunk("oversize", true, "call_ok");
    mcpPushChunk("small", true, "notify");
    mcpPushChunk("small", true, "id_null");
    mcpPushChunk("small", true, "parse_err");
    mcpPushChunk("small", true, "unknown");
    mcpPushChunk("small", true, "call_bad");
    mcpPushChunk("small", true, "call_ok");
    assertAllReportInvariants();

    mcpEnqueueSubmit(0);
    mcpEnqueueSubmit(1);
    assertAllReportInvariants();
    mcpFinishSubmit(0, true);
    mcpFinishSubmit(1, false);
    assertAllReportInvariants();

    mcpPushChunk("small", false, "init");
    mcpCloseStream("init");
    assertAllReportInvariants();

    resetHarness();
    assertAllReportInvariants();
  });

  test("stop-hook refuses symlinked/oversized budget & counter files, oversized stdin, and negative counters", async () => {
    const root = makeTempDir("vulpine-stop-tla-");
    const home = join(root, "home");
    const work = join(root, "work");
    const reports = join(root, "reports");
    const state = join(root, "state");
    mkdirSync(join(home, "missions"), { recursive: true });
    mkdirSync(work, { recursive: true });
    mkdirSync(join(state, "blocks"), { recursive: true });

    const mission = join(home, "missions", "stage-1-abc.md");
    writeFileSync(mission, "Objective: test symlinks\n");
    const realGoal = join(root, "secret-goal.json");
    writeFileSync(realGoal, JSON.stringify({ report_reminders: 0 }));
    symlinkSync(realGoal, join(home, "missions", "stage-1-abc.goal.json"));
    expect(await stopBlockBudget(mission)).toBe(MAX_STOP_BLOCKS);

    const hugeMission = join(home, "missions", "huge-2-abc.md");
    writeFileSync(hugeMission, `Report reminders: 0\n${"x".repeat(MAX_STOP_TEXT_BYTES + 64)}`);
    expect(await stopBlockBudget(hugeMission)).toBe(MAX_STOP_BLOCKS);

    const transcript = join(root, "t.jsonl");
    writeFileSync(
      transcript,
      `${JSON.stringify({ type: "user", message: { role: "user", content: `Your mission is in the file ${mission}` } })}\n` +
        `${JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: "stopped" }] } })}\n`,
    );
    const deps: StopDeps = { home, reportDir: reports, stateDir: state, roomFile: join(root, "room.jsonl"), parentArgs: async () => [] };
    const env = { HERDR_ENV: "1", HERDR_PANE_ID: "w4:p2", HOME: home };

    const hugeStdin = JSON.stringify({
      hook_event_name: "Stop",
      transcript_path: transcript,
      cwd: work,
      last_assistant_message: "a".repeat(MAX_STOP_STDIN_BYTES + 128),
    });
    expect((await judgeStop(hugeStdin, env, "claude", deps)).action).toBe("skip");

    const counterFile = join(state, "blocks", "w4_p2.json");
    writeFileSync(counterFile, JSON.stringify({ mission, count: -5 }));
    const stopPayload = JSON.stringify({
      hook_event_name: "Stop",
      session_id: "s1",
      transcript_path: transcript,
      cwd: work,
      stop_hook_active: false,
    });
    const actions: string[] = [];
    for (let i = 0; i < MAX_STOP_BLOCKS + 2; i += 1) {
      const verdict = await judgeStop(stopPayload, env, "claude", deps);
      actions.push(verdict.action);
      if (verdict.action !== "block") break;
    }
    expect(actions).toEqual([...Array(MAX_STOP_BLOCKS).fill("block"), "fallback"]);
  });

  test("mcp serve preserves split UTF-8 bytes, bounds oversized lines, and rejects explicit id:null", async () => {
    const root = makeTempDir("vulpine-mcp-tla-stream-");
    const reports = join(root, "reports");
    const env = { HERDR_ENV: "1", HERDR_PANE_ID: "w3:p1", HOME: root };
    const srv = createServer("claude", { env, cwd: () => root, parentArgs: async () => [], reportDir: reports, roomFile: join(root, "room.jsonl") });

    const nullIdResp = await handleMcpMessage({ jsonrpc: "2.0", id: null, method: "initialize" }, srv);
    expect(nullIdResp).toEqual({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "invalid request id" } });
    expect(await handleMcpMessage({ jsonrpc: "2.0", method: "notifications/initialized" }, srv)).toBeNull();

    const input = new PassThrough();
    const outChunks: string[] = [];
    const output = new Writable({
      write(chunk, _enc, cb) {
        outChunks.push(Buffer.isBuffer(chunk) ? chunk.toString("utf8") : String(chunk));
        cb();
      },
    });
    const serving = serve("claude", input, output, {
      env,
      cwd: () => root,
      parentArgs: async () => [],
      reportDir: reports,
      roomFile: join(root, "room.jsonl"),
    });

    const utf8Call = Buffer.from(
      `${JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "tools/call",
        params: {
          name: "submit_task_report",
          arguments: {
            status: "done",
            summary: "Verified split UTF-8 — em-dash intact.",
            evidence: [{ kind: "tests-run", text: "ok" }],
          },
        },
      })}\n`,
      "utf8",
    );
    const dashAt = utf8Call.indexOf(Buffer.from("—", "utf8"));
    expect(dashAt).toBeGreaterThan(0);
    input.write(utf8Call.subarray(0, dashAt + 1));
    input.write(utf8Call.subarray(dashAt + 1));

    input.write("x".repeat(MAX_MCP_LINE_BYTES + 16));
    input.write("more-dropped-bytes\n");
    input.write(`${JSON.stringify({ jsonrpc: "2.0", id: 2, method: "ping" })}`);
    input.end();

    await serving;
    const answers = outChunks
      .join("")
      .trim()
      .split("\n")
      .map((line) => decodeMcpAnswer(JSON.parse(line)));
    expect(answers.map((a) => a.id)).toEqual([1, null, 2]);
    expect(answers[1]!.error?.code).toBe(-32600);
    const saved = decodeSavedReport(JSON.parse(readFileSync(join(reports, "w3_p1.json"), "utf8")));
    expect(saved.summary).toBe("Verified split UTF-8 — em-dash intact.");
  });

  test("mcp submitReport serializes concurrent calls and advances past external stop-hook writes", async () => {
    const root = makeTempDir("vulpine-mcp-tla-seq-");
    const reports = join(root, "reports");
    const mission = join(root, "stage-1-xyz.md");
    writeFileSync(mission, "Objective: seq test\n");
    const env = { HERDR_ENV: "1", HERDR_PANE_ID: "w7:p4", HOME: root, VULPINE_STAGE_MISSION: mission };
    const srv = createServer("claude", {
      env,
      cwd: () => root,
      parentArgs: async () => [],
      reportDir: reports,
      roomFile: join(root, "room.jsonl"),
    });

    const [r1, r2] = await Promise.all([
      srv.submitReport({ status: "incomplete", summary: "First concurrent report." }),
      srv.submitReport({ status: "incomplete", summary: "Second concurrent report." }),
    ]);
    expect(r1.ok).toBe(true);
    expect(r2.ok).toBe(true);
    if (!r1.ok || !r2.ok) return;
    expect([r1.value.seq, r2.value.seq]).toEqual([1, 2]);

    const latestPath = join(reports, "w7_p4.json");
    const raw = readFileSync(latestPath, "utf8");
    writeFileSync(latestPath, raw.replace('"seq": 2', '"seq": 5'));

    const r3 = await srv.submitReport({ status: "done", summary: "Final report after stop-hook.", evidence: [{ kind: "tests-run", text: "pass" }] });
    expect(r3.ok).toBe(true);
    if (!r3.ok) return;
    expect(r3.value.seq).toBe(6);
  });
});
