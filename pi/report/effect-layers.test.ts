import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import { existsSync, statSync } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import {
  AdvisorySchema,
  ContextBandError,
  ContextBandKindSchema,
  ContextBandService,
  contextBandLive,
  evaluateContextAdvisoryEffect,
  OccupancySchema,
} from "./context-band.ts";
import {
  ContextWindowCatalog,
  ContextWindowError,
  contextWindowCatalogLive,
  modelContextWindow,
  modelContextWindowEffect,
  ModelNameSchema,
  resolveModelContextWindowEffect,
} from "./context-window.ts";
import {
  acceptReportEffect,
  HarnessKindSchema,
  HarnessReportError,
  HarnessRuntimeService,
  harnessReportEffect,
  harnessRuntimeLive,
  nextSeqEffect,
  ReportCarrierSchema,
  saveHarnessReportEffect,
} from "./harness.ts";
import vulpineReport, {
  EvidenceKindSchema,
  gitProvenanceEffect,
  HerdrPaneGateSchema,
  ReportStatusSchema,
  ReportStorageError,
  ReportStoreService,
  ReportValidationError,
  ReviewFindingCategorySchema,
  ReviewFindingPrioritySchema,
  ReviewVerdictSchema,
  reportStoreLive,
  StageFenceSchema,
  type TaskReport,
  UsageClassSchema,
  validateReportInputEffect,
  validateReviewFindingEffect,
  writeReportFilesEffect,
} from "./index.ts";
import { McpProtocolVersionSchema, McpRpcIdSchema } from "./mcp.ts";
import {
  assertPersistentClaudeMcpCleanEffect,
  buildSessionMcpConfigEffect,
  McpServerNameSchema,
  PersistentClaudeMcpError,
  SafeMcpEnvNameSchema,
  SafeMcpStringSchema,
  SessionMcpConfigError,
} from "./session_mcp_config.ts";
import {
  judgeStopEffect,
  StopActionSchema,
  StopHookError,
  StopHookRuntimeService,
  StopVerdictSchema,
  stopBlockBudgetEffect,
  stopHookRuntimeLive,
} from "./stop-hook.ts";
import {
  RUN_EVIDENCE_SCHEMA,
  RunSpoolRowSchema,
  recordToolRunEffect,
  runEvidenceForEffect,
  ToolHookError,
  ToolHookEventNameSchema,
  ToolSpoolService,
  toolSpoolLive,
} from "./tool-hook.ts";
import {
  buildRunEvidenceEffect,
  classifyToolResultEffect,
  VerifiedDoneError,
  verifiedDoneLive,
} from "./verified_done.ts";

function unwrapError<A, E>(exit: Exit.Exit<A, E>): E {
  if (Exit.isSuccess(exit)) throw new Error("expected Effect failure");
  const err = Cause.findErrorOption(exit.cause);
  if (Option.isNone(err)) throw new Error("expected typed Effect error");
  return err.value;
}

describe("context-window Effect v4 service & layer", () => {
  test("live layer resolves known models and fails with ContextWindowError on unknown models", () => {
    expect(modelContextWindow("opus[1m]")).toBe(1_000_000);
    expect(modelContextWindow("claude-sonnet-4-5")).toBe(200_000);
    expect(modelContextWindow("unknown-model")).toBeNull();

    const ok = Effect.runSync(
      Effect.gen(function* () {
        const catalog = yield* ContextWindowCatalog;
        const resolved = yield* catalog.resolve("claude-fable-5");
        const unknown = yield* catalog.lookup("mystery-model");
        return { resolved, unknown };
      }).pipe(Effect.provide(contextWindowCatalogLive)),
    );
    expect(ok).toEqual({ resolved: 1_000_000, unknown: null });

    const failExit = Effect.runSyncExit(
      Effect.gen(function* () {
        const catalog = yield* ContextWindowCatalog;
        return yield* catalog.resolve("mystery-model");
      }).pipe(Effect.provide(contextWindowCatalogLive)),
    );
    const err = unwrapError(failExit);
    expect(err).toBeInstanceOf(ContextWindowError);
    expect(err.code).toBe("unknown_model");
  });

  test("custom ContextWindowCatalog layer overrides modelContextWindowEffect", () => {
    const customLayer = Layer.succeed(ContextWindowCatalog, {
      lookup: (model) => Effect.succeed(model === "custom-2m" ? 2_000_000 : null),
      resolve: (model) =>
        model === "custom-2m"
          ? Effect.succeed(2_000_000)
          : Effect.fail(new ContextWindowError({ code: "unknown_model", model: String(model ?? ""), message: "unknown" })),
    });
    const tokens = Effect.runSync(modelContextWindowEffect("custom-2m").pipe(Effect.provide(customLayer)));
    expect(tokens).toBe(2_000_000);
  });
});

describe("context-band Effect v4 service, schemas & tagged errors", () => {
  const sampleClaudeTranscript = `${JSON.stringify({ type: "user", message: { role: "user", content: "go" } })}\n${JSON.stringify({
    type: "assistant",
    message: { usage: { input_tokens: 1000, cache_creation_input_tokens: 0, cache_read_input_tokens: 145_000 } },
  })}\n`;

  test("live ContextBandService evaluates advisory and validates schemas", () => {
    expect(Schema.decodeUnknownSync(ContextBandKindSchema)("claude")).toBe("claude");
    expect(Schema.decodeUnknownSync(ContextBandKindSchema)("codex")).toBe("codex");
    expect(Option.isNone(Schema.decodeUnknownOption(ContextBandKindSchema)("other"))).toBe(true);

    const out = Effect.runSync(
      Effect.gen(function* () {
        const svc = yield* ContextBandService;
        const adv = yield* svc.evaluate(sampleClaudeTranscript, {}, "claude");
        const formatted = adv ? yield* svc.formatOutput(adv) : "";
        return { adv, formatted };
      }).pipe(Effect.provide(contextBandLive)),
    );
    expect(out.adv?.band).toBe(70);
    expect(Schema.decodeUnknownSync(AdvisorySchema)(out.adv)).toEqual(out.adv!);
    expect(Schema.decodeUnknownSync(OccupancySchema)({ tokens: out.adv!.tokens, window: out.adv!.window, percent: out.adv!.percent, band: out.adv!.band })).toMatchObject({ band: 70 });
    expect(JSON.parse(out.formatted).hookSpecificOutput.additionalContext).toContain("[vulpine-report context band 70%]");
  });

  test("evaluateContextAdvisoryEffect fails with ContextBandError on invalid transcript or kind", () => {
    const badTranscript = unwrapError(Effect.runSyncExit(evaluateContextAdvisoryEffect(null as never, {}, "claude")));
    expect(badTranscript).toBeInstanceOf(ContextBandError);
    expect(badTranscript.code).toBe("invalid_transcript");

    const badKind = unwrapError(Effect.runSyncExit(evaluateContextAdvisoryEffect("", {}, "pi" as never)));
    expect(badKind).toBeInstanceOf(ContextBandError);
    expect(badKind.code).toBe("invalid_kind");
  });
});

describe("index.ts Effect v4 schemas, validation, and ReportStoreService", () => {
  let root = "";

  beforeAll(() => {
    root = fixtureDir("vulpine-effect-index");
  });

  afterAll(() => {
    if (root) removeFixture(root);
  });

  test("schemas and Effect validators enforce contract invariants", () => {
    expect(Schema.decodeUnknownSync(ReportStatusSchema)("done")).toBe("done");
    expect(Schema.decodeUnknownSync(EvidenceKindSchema)("tests-run")).toBe("tests-run");
    expect(Schema.decodeUnknownSync(ReviewVerdictSchema)("ACCEPT")).toBe("ACCEPT");
    expect(Schema.decodeUnknownSync(StageFenceSchema)({ nonce: "f-0123456789abcdef", attempt: 2 })).toEqual({ nonce: "f-0123456789abcdef", attempt: 2 });

    Effect.runSync(validateReportInputEffect({ status: "done", summary: "Ported modules.", evidence: [{ kind: "tests-run", text: "bun test passed" }] }));
    const badReport = unwrapError(Effect.runSyncExit(validateReportInputEffect({ status: "done", summary: "Fixed." })));
    expect(badReport).toBeInstanceOf(ReportValidationError);
    expect(badReport.code).toBe("invalid_params");

    const finding = Effect.runSync(
      validateReviewFindingEffect({
        title: "Missing guard",
        body: "Checks must reject symlinks.",
        priority: "P1",
        confidence: 0.9,
        category: "security",
        code_location: { file_path: "src/store.ts", line: 12 },
      }),
    );
    expect(finding.priority).toBe("P1");
    const badFinding = unwrapError(Effect.runSyncExit(validateReviewFindingEffect({ title: "" })));
    expect(badFinding).toBeInstanceOf(ReportValidationError);
    expect(badFinding.code).toBe("invalid_finding");
  });

  test("writeReportFilesEffect rejects unsafe names with ReportStorageError and writes with reportStoreLive", async () => {
    const sampleReport: TaskReport = {
      schema: "vulpine.agent-report/v1",
      pane_id: "w1:p2",
      seq: 1,
      at: "2026-12-19T00:00:00.000Z",
      status: "done",
      summary: "Effect write test.",
      evidence: [{ kind: "tests-run", text: "bun test" }],
      references: [],
      next_steps: [],
      blocked_on: null,
      cwd: root,
      agent: "pi",
      session_path: null,
      mission_file: null,
      goal: null,
      first_report: true,
    };

    const badStem = unwrapError(await Effect.runPromiseExit(writeReportFilesEffect(root, "../escape", sampleReport).pipe(Effect.provide(reportStoreLive))));
    expect(badStem).toBeInstanceOf(ReportStorageError);
    expect(badStem.code).toBe("invalid_name");

    const dir = path.join(root, "reports");
    const written = await Effect.runPromise(writeReportFilesEffect(dir, "w1_p2", sampleReport, "mission-1").pipe(Effect.provide(reportStoreLive)));
    expect(existsSync(written.latest)).toBe(true);
    expect(statSync(written.latest).mode & 0o777).toBe(0o600);
    expect(existsSync(path.join(dir, "by-mission", "mission-1.jsonl"))).toBe(true);

    const git = await Effect.runPromise(gitProvenanceEffect(root).pipe(Effect.provide(reportStoreLive)));
    expect(git.head_sha).toBeNull();
  });

  test("vulpineReport accepts an injected ReportStoreService test layer", async () => {
    const envKeys = ["HERDR_ENV", "HERDR_PANE_ID"] as const;
    const saved = Object.fromEntries(envKeys.map((k) => [k, process.env[k]]));
    Object.assign(process.env, { HERDR_ENV: "1", HERDR_PANE_ID: "w8:p9" });
    const savedReports: TaskReport[] = [];
    const postedRooms: unknown[] = [];
    const mockStore = Layer.succeed(ReportStoreService, {
      writeReport: (dir, stem, report) => {
        savedReports.push(report);
        return Effect.succeed({ latest: path.join(dir, `${stem}.json`), history: path.join(dir, `${stem}.jsonl`) });
      },
      appendRoom: (_file, row) => {
        postedRooms.push(row);
        return Effect.void;
      },
      gitProvenance: () => Effect.succeed({ head_sha: "0123456789abcdef0123456789abcdef01234567", dirty: false, dirty_paths: 0, git_toplevel: root }),
    });

    try {
      let registered: { execute: (id: string, params: unknown) => Promise<{ details: { ok: boolean; seq: number; room: string } }> } | null = null;
      const fakePi = {
        on: () => {},
        registerTool: (tool: typeof registered) => {
          registered = tool;
        },
      };
      vulpineReport(fakePi, { reportStore: mockStore });
      expect(registered).not.toBeNull();
      const res = await registered!.execute("call-1", {
        status: "done",
        summary: "Verified injected ReportStoreService layer.",
        evidence: [{ kind: "tests-run", text: "effect layer test" }],
      });
      expect(res.details.ok).toBe(true);
      expect(res.details.seq).toBe(1);
      expect(res.details.room).toBe("posted");
      expect(savedReports).toHaveLength(1);
      expect(savedReports[0]!.head_sha).toBe("0123456789abcdef0123456789abcdef01234567");
      expect(postedRooms).toHaveLength(1);
    } finally {
      for (const [k, v] of Object.entries(saved)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
    }
  });
});

describe("tool-hook Effect v4 service, schema & tagged error", () => {
  test("in-memory ToolSpoolService layer records and replays run evidence without disk I/O", async () => {
    const lines: string[] = [];
    const memoryLayer = Layer.succeed(ToolSpoolService, {
      appendRow: (_file, row) => {
        expect(Schema.decodeUnknownSync(RunSpoolRowSchema)(row).schema).toBe(RUN_EVIDENCE_SCHEMA);
        lines.push(JSON.stringify(row));
        return Effect.succeed("recorded" as const);
      },
      readSpool: () => Effect.succeed(lines.join("\n")),
      missionMtimeMs: () => Effect.succeed(Date.parse("2026-12-19T00:00:00.000Z")),
    });

    const env = { HERDR_ENV: "1", HERDR_PANE_ID: "w3:p4", VULPINE_STAGE_MISSION: "/mock/missions/stage.md" };
    const now = () => new Date("2026-12-19T00:05:00.000Z");

    const editPayload = JSON.stringify({
      hook_event_name: "PostToolUse",
      session_id: "sess-a",
      tool_name: "Edit",
      tool_input: { file_path: "/mock/work/a.ts" },
      tool_response: {},
    });
    const checkPayload = JSON.stringify({
      hook_event_name: "PostToolUse",
      session_id: "sess-a",
      tool_name: "Bash",
      tool_input: { command: "bun test" },
      tool_response: { stdout: " 3 pass\n 0 fail\n", stderr: "" },
    });

    const r1 = await Effect.runPromise(recordToolRunEffect(editPayload, env, { home: "/mock/home", now }).pipe(Effect.provide(memoryLayer)));
    const r2 = await Effect.runPromise(recordToolRunEffect(checkPayload, env, { home: "/mock/home", now }).pipe(Effect.provide(memoryLayer)));
    expect([r1, r2]).toEqual(["recorded", "recorded"]);

    const evidence = await Effect.runPromise(runEvidenceForEffect("/mock/home", "w3:p4", "/mock/missions/stage.md").pipe(Effect.provide(memoryLayer)));
    expect(evidence).toMatchObject({ mutations: 1, checks_passed: 1, fresh_checks_passed: 1, verified: "verified" });

    const badJson = unwrapError(await Effect.runPromiseExit(recordToolRunEffect("{broken", env, { home: "/mock/home", now }).pipe(Effect.provide(toolSpoolLive))));
    expect(badJson).toBeInstanceOf(ToolHookError);
    expect(badJson.code).toBe("invalid_json");
  });
});

describe("harness Effect v4 service, schemas & tagged errors", () => {
  test("in-memory HarnessRuntimeService + ReportStoreService builds, sequences, and saves reports", async () => {
    expect(Schema.decodeUnknownSync(HarnessKindSchema)("claude")).toBe("claude");
    expect(Schema.decodeUnknownSync(ReportCarrierSchema)("stop-hook")).toBe("stop-hook");

    const saved: unknown[] = [];
    const mockHarness = Layer.succeed(HarnessRuntimeService, {
      readOptionalText: (file) =>
        Effect.succeed(
          file.endsWith(".goal.json")
            ? JSON.stringify({ schema: "herdr.goal/v1", objective: "Port harness", acceptance: ["tests green"], fence: { nonce: "f-0123456789abcdef", attempt: 1 } })
            : "Objective: Port harness\n",
        ),
      realpath: (_target, fallback) => Effect.succeed(fallback),
      ancestorArgs: () => Effect.succeed([]),
      runEvidenceFor: () => Effect.succeed(null),
      latestReport: () => Effect.succeed({ schema: "vulpine.agent-report/v1", mission_file: "/mock/m.md", seq: 2 }),
      writeReport: (dir, stem, report) => {
        saved.push(report);
        return Effect.succeed({ latest: path.join(dir, `${stem}.json`), history: path.join(dir, `${stem}.jsonl`) });
      },
      appendRoom: () => Effect.succeed("posted" as const),
    });
    const mockStore = Layer.succeed(ReportStoreService, {
      writeReport: (dir, stem) => Effect.succeed({ latest: path.join(dir, `${stem}.json`), history: path.join(dir, `${stem}.jsonl`) }),
      appendRoom: () => Effect.void,
      gitProvenance: () => Effect.succeed({ head_sha: null, dirty: false, dirty_paths: 0, git_toplevel: null }),
    });
    const combined = Layer.merge(mockHarness, mockStore);

    const ctx = {
      kind: "claude" as const,
      carrier: "mcp" as const,
      pane_id: "w2:p5",
      cwd: "/mock/work",
      mission_file: "/mock/m.md",
      seq: 3,
      at: "2026-12-19T00:00:00.000Z",
      home: "/mock/home",
    };
    const next = await Effect.runPromise(nextSeqEffect("w2:p5", "/mock/m.md", "/mock/reports").pipe(Effect.provide(combined)));
    expect(next).toBe(3);

    const report = await Effect.runPromise(
      acceptReportEffect({ status: "done", summary: "Harness Effect test.", evidence: [{ kind: "tests-run", text: "ok" }] }, ctx).pipe(Effect.provide(combined)),
    );
    expect(report.agent).toBe("claude");
    expect(report.fence).toEqual({ nonce: "f-0123456789abcdef", attempt: 1 });

    const direct = await Effect.runPromise(
      harnessReportEffect({ status: "incomplete", summary: "Partial progress." }, ctx).pipe(Effect.provide(combined)),
    );
    expect(direct.status).toBe("incomplete");

    const persisted = await Effect.runPromise(saveHarnessReportEffect(report, "/mock/reports", "/mock/room.jsonl").pipe(Effect.provide(combined)));
    expect(persisted.room).toBe("posted");
    expect(saved).toHaveLength(1);

    const invalidInput = unwrapError(await Effect.runPromiseExit(acceptReportEffect({ status: "done", summary: "Missing evidence." }, ctx).pipe(Effect.provide(combined))));
    expect(invalidInput).toBeInstanceOf(HarnessReportError);
    expect(invalidInput.code).toBe("invalid_report");

    const invalidPane = unwrapError(
      await Effect.runPromiseExit(saveHarnessReportEffect({ ...report, pane_id: "bad-pane" }, "/mock/reports", "/mock/room.jsonl").pipe(Effect.provide(harnessRuntimeLive))),
    );
    expect(invalidPane).toBeInstanceOf(HarnessReportError);
    expect(invalidPane.code).toBe("invalid_pane_id");
  });
});

describe("stop-hook Effect v4 service, schemas & layer composition", () => {
  test("judgeStopEffect & stopBlockBudgetEffect run cleanly over mock layers and enforce fail-silent errors", async () => {
    expect(Schema.decodeUnknownSync(StopActionSchema)("block")).toBe("block");

    const writtenJson = new Map<string, unknown>();
    const savedReports: unknown[] = [];
    const mockStopRuntime = Layer.succeed(StopHookRuntimeService, {
      readSlice: (_file, from) =>
        Effect.succeed(
          from === "head"
            ? `${JSON.stringify({ type: "user", message: { role: "user", content: "Your mission is in the file /mock/m.md — read it" } })}\n`
            : `${JSON.stringify({ type: "assistant", message: { content: [{ type: "text", text: "Still working." }] } })}\n`,
        ),
      readTextOptional: (file) =>
        Effect.succeed(
          file.endsWith(".goal.json")
            ? JSON.stringify({ report_reminders: 1 })
            : file.endsWith(".md")
              ? "Objective: test\n"
              : writtenJson.has(file)
                ? JSON.stringify(writtenJson.get(file))
                : null,
        ),
      statMtimeMs: () => Effect.succeed(Date.parse("2026-12-19T00:00:00.000Z")),
      writeJson: (file, value) => {
        writtenJson.set(file, value);
        return Effect.void;
      },
      parentArgs: () => Effect.succeed([]),
      now: () => Effect.succeed(new Date("2026-12-19T00:10:00.000Z")),
    });
    const mockBand = Layer.succeed(ContextBandService, {
      evaluate: () =>
        Effect.succeed({
          tokens: 150_000,
          window: 200_000,
          percent: 75,
          band: 70,
          text: "[vulpine-report context band 70%] Write handoff.",
        }),
      formatOutput: (a) => Effect.succeed(JSON.stringify({ hookSpecificOutput: { hookEventName: "Stop", additionalContext: a.text } })),
    });
    const mockHarness = Layer.succeed(HarnessRuntimeService, {
      readOptionalText: () => Effect.succeed(null),
      realpath: (_t, f) => Effect.succeed(f),
      ancestorArgs: () => Effect.succeed([]),
      runEvidenceFor: () => Effect.succeed(null),
      latestReport: () => Effect.succeed(null),
      writeReport: (dir, stem, r) => {
        savedReports.push(r);
        return Effect.succeed({ latest: path.join(dir, `${stem}.json`), history: path.join(dir, `${stem}.jsonl`) });
      },
      appendRoom: () => Effect.succeed("posted" as const),
    });
    const mockStore = Layer.succeed(ReportStoreService, {
      writeReport: (dir, stem) => Effect.succeed({ latest: path.join(dir, `${stem}.json`), history: path.join(dir, `${stem}.jsonl`) }),
      appendRoom: () => Effect.void,
      gitProvenance: () => Effect.succeed({ head_sha: null, dirty: false, dirty_paths: 0, git_toplevel: null }),
    });
    const testLayer = Layer.mergeAll(mockStopRuntime, mockBand, mockHarness, mockStore);

    const budget = await Effect.runPromise(stopBlockBudgetEffect("/mock/m.md").pipe(Effect.provide(mockStopRuntime)));
    expect(budget).toBe(1);

    const env = { HERDR_ENV: "1", HERDR_PANE_ID: "w4:p2", HOME: "/mock/home" };
    const stdin = JSON.stringify({
      hook_event_name: "Stop",
      session_id: "s1",
      transcript_path: "/mock/t.jsonl",
      cwd: "/mock/work",
      stop_hook_active: false,
    });
    const verdict = await Effect.runPromise(
      judgeStopEffect(stdin, env, "claude", { home: "/mock/home", reportDir: "/mock/reports", stateDir: "/mock/state", roomFile: "/mock/room.jsonl" }).pipe(
        Effect.provide(testLayer),
      ),
    );
    expect(Schema.decodeUnknownSync(StopVerdictSchema)(verdict).action).toBe("block");
    expect(JSON.parse(verdict.stdout).reason).toContain("[vulpine-report context band 70%]");

    const failingStopRuntime = Layer.succeed(StopHookRuntimeService, {
      readSlice: () => Effect.succeed(`${JSON.stringify({ type: "user", message: { role: "user", content: "Your mission is in the file /mock/m.md — read it" } })}\n`),
      readTextOptional: () => Effect.succeed(null),
      statMtimeMs: () => Effect.succeed(0),
      writeJson: () => Effect.fail(new StopHookError({ code: "io_failed", message: "disk full" })),
      parentArgs: () => Effect.succeed([]),
      now: () => Effect.succeed(new Date("2026-12-19T00:10:00.000Z")),
    });
    const failSilent = await Effect.runPromise(
      judgeStopEffect(stdin, env, "claude", { home: "/mock/home", reportDir: "/mock/reports", stateDir: "/mock/state", roomFile: "/mock/room.jsonl" }).pipe(
        Effect.provide(Layer.mergeAll(failingStopRuntime, mockBand, mockHarness, mockStore)),
      ),
    );
    expect(failSilent.action).toBe("skip");
    expect(failSilent.detail).toBe("error");
    expect(failSilent.stdout).toBe("");

    const liveSmoke = await Effect.runPromise(
      judgeStopEffect("not-json", env, "claude", { home: "/mock/home", stateDir: "/mock/state" }).pipe(
        Effect.provide(Layer.mergeAll(stopHookRuntimeLive({ home: "/mock/home", stateDir: "/mock/state" }), contextBandLive, harnessRuntimeLive, reportStoreLive)),
      ),
    );
    expect(liveSmoke).toEqual({ stdout: "", action: "skip", detail: "not_json" });
    expect(savedReports).toHaveLength(0);
  });
});

describe("closed Effect v4 schemas, typed errors & Effect.gen seams", () => {
  test("decodes closed schemas and surfaces typed errors across modules without nested runSyncExit", async () => {
    expect(Schema.decodeUnknownSync(ModelNameSchema)("opus[1m]")).toBe("opus[1m]");
    expect(Effect.runSync(resolveModelContextWindowEffect("opus[1m]").pipe(Effect.provide(contextWindowCatalogLive)))).toBe(1_000_000);

    expect(Schema.decodeUnknownSync(ReviewFindingPrioritySchema)("P0")).toBe("P0");
    expect(Schema.decodeUnknownSync(ReviewFindingCategorySchema)("security")).toBe("security");
    expect(Schema.decodeUnknownSync(UsageClassSchema)("metered")).toBe("metered");
    expect(Schema.decodeUnknownSync(HerdrPaneGateSchema)({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p2" }).HERDR_PANE_ID).toBe("w1:p2");
    expect(Schema.decodeUnknownSync(McpRpcIdSchema)("req-1")).toBe("req-1");
    expect(Schema.decodeUnknownSync(McpProtocolVersionSchema)("2025-06-18")).toBe("2025-06-18");
    expect(Schema.decodeUnknownSync(ToolHookEventNameSchema)("PostToolUse")).toBe("PostToolUse");
    expect(Schema.decodeUnknownSync(SafeMcpStringSchema)("ok")).toBe("ok");
    expect(Schema.decodeUnknownSync(SafeMcpEnvNameSchema)("HERDR_ENV")).toBe("HERDR_ENV");
    expect(Schema.decodeUnknownSync(McpServerNameSchema)("vulpine-report")).toBe("vulpine-report");

    const nestedFindingErr = unwrapError(
      Effect.runSyncExit(
        validateReportInputEffect({
          status: "done",
          summary: "Checked review finding inside Effect.gen.",
          evidence: [{ kind: "review-finding", text: JSON.stringify({ title: "x", body: "b", priority: "P9", confidence: 0.5, category: "bug", code_location: { file_path: "a.ts", line: 1 } }) }],
        }),
      ),
    );
    expect(nestedFindingErr).toBeInstanceOf(ReportValidationError);
    expect(nestedFindingErr.code).toBe("invalid_params");
    expect(nestedFindingErr.message).toBe("review-finding priority must be P0, P1, P2, or P3");

    const badEventErr = unwrapError(Effect.runSyncExit(classifyToolResultEffect("not-an-object")));
    expect(badEventErr).toBeInstanceOf(VerifiedDoneError);
    expect(badEventErr.code).toBe("invalid_event");
    const runEv = Effect.runSync(
      buildRunEvidenceEffect([{ toolName: "bash", command: "bun test", exitCode: 0, output: " 2 pass\n 0 fail\n" }]).pipe(
        Effect.provide(verifiedDoneLive),
      ),
    );
    expect(runEv.verified_done).toBe(true);

    const badCfgErr = unwrapError(await Effect.runPromiseExit(buildSessionMcpConfigEffect({ configPath: "" })));
    expect(badCfgErr).toBeInstanceOf(SessionMcpConfigError);
    expect(badCfgErr.code).toBe("invalid_options");

    const staleClaudeErr = unwrapError(
      Effect.runSyncExit(assertPersistentClaudeMcpCleanEffect({ mcpServers: { "vulpine-report": { command: "node" } } })),
    );
    expect(staleClaudeErr).toBeInstanceOf(PersistentClaudeMcpError);
    expect(staleClaudeErr.code).toBe("stale_persistent_mcp");
  });
});
