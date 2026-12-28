// What the MCP server (mcp.ts) and the Stop hook (stop-hook.ts) share: the same report file, validator and writer as the
// pi extension, for a Claude Code, Codex or OpenCode agent.

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { execFile } from "node:child_process";
import { promises as fs, realpathSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  appendFileNoFollow,
  buildReport,
  EVIDENCE_KINDS,
  gitProvenanceEffect,
  goalFileForMission,
  type Handoff,
  handoffForCwd,
  handoffsLedger,
  MAX_EVIDENCE_ITEMS,
  MAX_NEXT_STEPS,
  MAX_REFERENCES,
  REVIEW_FINDING_TEXT_MAX_CHARS,
  missionFileFromArgv,
  missionSlug,
  parseGoalRecord,
  parseStageFence,
  readRegularTextBounded,
  type ReportPrompt,
  type ReportUsage,
  REPORT_STATUSES,
  ReportStoreService,
  reportStoreLive,
  reportDir,
  reportFileStem,
  REVIEW_VERDICTS,
  roomFile,
  roomRowForReport,
  runReportEffectOrThrow,
  type RunEvidenceRecord,
  SUMMARY_MAX_CHARS,
  type TaskReport,
  validateReportInputEffect,
  writeReportFilesEffect,
} from "./index.ts";
import { runEvidenceForEffect, toolSpoolLive } from "./tool-hook.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { readonly [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

export const HARNESS_KINDS = ["claude", "codex", "opencode"] as const;
export const HarnessKindSchema = Schema.Literals(HARNESS_KINDS);
export type HarnessKind = typeof HarnessKindSchema.Type;
export const ReportCarrierSchema = Schema.Literals(["mcp", "stop-hook", "hook-spool"]);
export type ReportCarrier = typeof ReportCarrierSchema.Type;

export class HarnessReportError extends Data.TaggedError("HarnessReportError")<{
  readonly code: "invalid_pane_id" | "invalid_report" | "write_failed";
  readonly message: string;
}> {}

const decodeHarnessKind = Schema.decodeUnknownResult(HarnessKindSchema);
const PlainRecordFromJsonSchema = Schema.fromJsonString(Schema.Record(Schema.String, Schema.Json));
const decodePlainRecordFromJson = Schema.decodeUnknownResult(PlainRecordFromJsonSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodeInt = Schema.decodeUnknownResult(Schema.Int);

export function harnessKind(value: unknown): HarnessKind | null {
  const decoded = decodeHarnessKind(value);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

/** The harness kind after `flag` in argv (`--kind codex`), or null. */
export function kindArg(flag: string, argv: readonly string[] = process.argv): HarnessKind | null {
  const at = argv.indexOf(flag);
  return at > 0 ? harnessKind(argv[at + 1]) : null;
}

/** Is the module at `metaUrl` the process's entry (`node <bundle>`), not an import? */
export function isEntryModule(metaUrl: string): boolean {
  try {
    return !!process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(metaUrl));
  } catch {
    return false;
  }
}

/** A report another harness submitted: vulpine-report's record with the harness named. */
export type HarnessReport = Omit<TaskReport, "agent" | "agent_kind"> & {
  agent: HarnessKind;
  agent_kind: HarnessKind;
  carrier: ReportCarrier;
};

/** submit_task_report's parameters as plain JSON Schema (enum, not anyOf of
 * consts: codex reads a subset of JSON Schema). The bounds are vulpine-report's
 * own constants; validateReportInput stays the authority. */
export function submitTaskReportJsonSchema(): JsonRecord {
  const line = (max: number) => ({ type: "string", minLength: 1, maxLength: max });
  return {
    type: "object",
    properties: {
      status: { type: "string", enum: [...REPORT_STATUSES], description: "done (with evidence), blocked (say blocked_on) or incomplete" },
      summary: { ...line(SUMMARY_MAX_CHARS), description: "one or two plain sentences in your own words" },
      evidence: {
        type: "array",
        maxItems: MAX_EVIDENCE_ITEMS,
        items: {
          type: "object",
          properties: { kind: { type: "string", enum: [...EVIDENCE_KINDS] }, text: line(REVIEW_FINDING_TEXT_MAX_CHARS) },
          required: ["kind", "text"],
          additionalProperties: false,
        },
      },
      references: { type: "array", maxItems: MAX_REFERENCES, items: line(300) },
      next_steps: { type: "array", maxItems: MAX_NEXT_STEPS, items: line(300) },
      blocked_on: line(300),
      verdict: { type: "string", enum: [...REVIEW_VERDICTS], description: "a review's verdict: ACCEPT (nothing must change) or REVISE" },
    },
    required: ["status", "summary"],
    additionalProperties: false,
  };
}

export const SUBMIT_TASK_REPORT_DESCRIPTION =
  "Report the outcome of your mission against its objective and acceptance lines. Call it ONCE when " +
  "you are finished, blocked, or stopping short: status done (needs evidence such as " +
  "tests-run or changed-files), blocked (say blocked_on), or incomplete. summary = one or " +
  "two plain sentences in your own words; evidence = what you " +
  "actually ran or changed, not promises. Do not report done for work you did not verify. " +
  "A review gives verdict = ACCEPT (nothing must change) or REVISE (something must be fixed).";

/** The last `REPORT: {json}` line of an agent's final message, parsed; null
 * when there is none or it is not a JSON object. The Stop hook and the spool
 * read accept it from an agent whose harness has no submit_task_report. */
export function reportLineFrom(text: unknown): JsonRecord | null {
  const decodedText = decodeString(text);
  if (Result.isFailure(decodedText)) return null;
  const lines = decodedText.success.split(/\r?\n/);
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const m = /^\s*(?:[`*_>]+\s*)?REPORT:\s*(\{.*\})\s*`*\s*$/.exec(lines[i]);
    if (!m) continue;
    const parsed = decodePlainRecordFromJson(m[1]);
    return Result.isSuccess(parsed) ? Object.fromEntries(Object.entries(parsed.success)) : null;
  }
  return null;
}

async function readAncestorArgsFs(depth: number, startPid: number): Promise<string[]> {
  const out: string[] = [];
  let pid = startPid;
  for (let i = 0; i < depth && pid > 1; i += 1) {
    const line = await new Promise<string>((resolve) =>
      execFile("/bin/ps", ["-o", "ppid=,args=", "-p", String(pid)], { timeout: 3_000 }, (error, stdout) => resolve(error ? "" : String(stdout).trim())),
    );
    const m = /^(\d+)\s+(.*)$/s.exec(line);
    if (!m) break;
    out.push(m[2]);
    pid = Number(m[1]);
  }
  return out;
}

/** The parent processes' argv text, nearest first (`ps -o ppid=,args=`), so a
 * child of the harness finds the mission pointer the harness was started
 * with. Never throws; [] when ps is unreadable. */
export async function ancestorArgs(depth = 3, startPid = process.ppid): Promise<string[]> {
  return Effect.runPromise(
    Effect.gen(function* () {
      const runtime = yield* HarnessRuntimeService;
      return yield* runtime.ancestorArgs(depth, startPid);
    }).pipe(Effect.provide(harnessRuntimeLive)),
  );
}

/** The staged mission named by the pointer in any of these texts. */
export function missionFromTexts(texts: readonly string[]): string | null {
  return missionFileFromArgv(texts);
}

export type HarnessContext = {
  kind: HarnessKind;
  carrier: ReportCarrier;
  pane_id: string;
  cwd: string;
  mission_file: string | null;
  session_path?: string | null;
  seq: number;
  at?: string;
  home?: string;
  usage?: ReportUsage;
  prompt?: ReportPrompt;
};

export const MAX_HARNESS_TEXT_BYTES = 1024 * 1024;
const MAX_LATEST_REPORT_BYTES = MAX_HARNESS_TEXT_BYTES;

async function readOptional<T>(op: () => Promise<T>, fallback: T): Promise<T> {
  try {
    return await op();
  } catch {
    return fallback;
  }
}

async function readLatestReportFs(paneId: string, dir: string): Promise<JsonRecord | null> {
  const stem = reportFileStem(paneId);
  if (!stem) return null;
  const raw = await readRegularTextBounded(path.join(dir, `${stem}.json`), MAX_LATEST_REPORT_BYTES);
  if (raw === null) return null;
  const parsed = decodePlainRecordFromJson(raw);
  if (Result.isFailure(parsed) || parsed.success.schema !== "vulpine.agent-report/v1") return null;
  return Object.fromEntries(Object.entries(parsed.success));
}

export class HarnessRuntimeService extends Context.Service<
  HarnessRuntimeService,
  {
    readonly readOptionalText: (file: string) => Effect.Effect<string | null>;
    readonly realpath: (target: string, fallback: string) => Effect.Effect<string>;
    readonly ancestorArgs: (depth: number, startPid: number) => Effect.Effect<string[]>;
    readonly runEvidenceFor: (home: string, paneId: string, mission: string | null) => Effect.Effect<RunEvidenceRecord | null>;
    readonly latestReport: (paneId: string, dir: string) => Effect.Effect<JsonRecord | null>;
    readonly writeReport: (
      dir: string,
      stem: string,
      report: HarnessReport,
    ) => Effect.Effect<{ latest: string; history: string }, HarnessReportError>;
    readonly appendRoom: (roomPath: string, row: JsonRecord) => Effect.Effect<"posted" | "not_posted">;
  }
>()("vulpine/vulpine-report/HarnessRuntimeService") {}

export const harnessRuntimeLive: Layer.Layer<HarnessRuntimeService> = Layer.succeed(HarnessRuntimeService, {
  readOptionalText: (file) => Effect.promise(() => readRegularTextBounded(file, MAX_HARNESS_TEXT_BYTES)),
  realpath: (target, fallback) => Effect.promise(() => readOptional(() => fs.realpath(target), fallback)),
  ancestorArgs: (depth, startPid) => Effect.promise(() => readAncestorArgsFs(depth, startPid)),
  runEvidenceFor: (home, paneId, mission) => runEvidenceForEffect(home, paneId, mission).pipe(Effect.provide(toolSpoolLive)),
  latestReport: (paneId, dir) => Effect.promise(() => readLatestReportFs(paneId, dir)),
  writeReport: (dir, stem, report) =>
    writeReportFilesEffect(dir, stem, report as never, report.mission).pipe(
      Effect.provide(reportStoreLive),
      Effect.mapError((err) => new HarnessReportError({ code: "write_failed", message: err.message })),
    ),
  appendRoom: (roomPath, row) =>
    Effect.tryPromise({
      try: async () => {
        await fs.mkdir(path.dirname(roomPath), { recursive: true, mode: 0o700 });
        await appendFileNoFollow(roomPath, `${JSON.stringify(row)}\n`);
        return "posted" as const;
      },
      catch: () => "not_posted" as const,
    }).pipe(Effect.catch(() => Effect.succeed("not_posted" as const))),
});

const harnessLiveLayer = Layer.merge(harnessRuntimeLive, reportStoreLive);

/** vulpine-report's record for a validated submit_task_report call from another
 * harness: the goal sidecar, the git provenance and the handoff as a pi
 * report carries them (every field it cannot read is null). */
export function harnessReportEffect(
  params: any,
  ctx: HarnessContext,
): Effect.Effect<HarnessReport, never, HarnessRuntimeService | ReportStoreService> {
  return Effect.gen(function* () {
    const runtime = yield* HarnessRuntimeService;
    const home = ctx.home ?? (process.env.HOME || os.homedir());
    const goalFile = goalFileForMission(ctx.mission_file);
    const goalRaw = goalFile ? yield* runtime.readOptionalText(goalFile) : null;
    const goal: TaskReport["goal"] = goalRaw ? parseGoalRecord(goalRaw) : null;
    const missionRaw = ctx.mission_file ? yield* runtime.readOptionalText(ctx.mission_file) : null;
    const fence = parseStageFence(goalRaw, missionRaw);
    const git = yield* gitProvenanceEffect(ctx.cwd);
    const where = yield* runtime.realpath(git.git_toplevel ?? ctx.cwd, ctx.cwd);
    const ledgerText = yield* runtime.readOptionalText(handoffsLedger(home));
    const handoff: Handoff | null = ledgerText !== null ? handoffForCwd(ledgerText, where) : null;
    const at = ctx.at ?? new Date().toISOString();
    const stem = reportFileStem(ctx.pane_id) ?? "pane";
    const runEvidence = yield* runtime.runEvidenceFor(home, ctx.pane_id, ctx.mission_file);
    const report = buildReport(params, {
      ...(runEvidence ? { run_evidence: runEvidence } : {}),
      pane_id: ctx.pane_id,
      seq: ctx.seq,
      at,
      cwd: ctx.cwd,
      session_path: ctx.session_path ?? null,
      mission_file: ctx.mission_file,
      goal,
      fence,
      first_report: ctx.seq === 1,
      ...(ctx.usage ? { usage: ctx.usage } : {}),
      ...(ctx.prompt ? { prompt: ctx.prompt } : {}),
      provenance: {
        mission: missionSlug(ctx.mission_file, handoff, stem, at),
        head_sha: git.head_sha,
        base_sha: handoff?.base_sha ?? null,
        dirty: git.dirty,
        dirty_paths: git.dirty_paths,
        provider: null,
        model: null,
        handoff,
      },
    });
    return { ...report, agent: ctx.kind, agent_kind: ctx.kind, carrier: ctx.carrier };
  });
}

export async function harnessReport(params: any, ctx: HarnessContext): Promise<HarnessReport> {
  return Effect.runPromise(harnessReportEffect(params, ctx).pipe(Effect.provide(harnessLiveLayer)));
}

/** The pane's latest report on this host, parsed; null when there is none. */
export async function latestReport(paneId: string, dir = reportDir()): Promise<JsonRecord | null> {
  return Effect.runPromise(
    Effect.gen(function* () {
      const runtime = yield* HarnessRuntimeService;
      return yield* runtime.latestReport(paneId, dir);
    }).pipe(Effect.provide(harnessRuntimeLive)),
  );
}

/** The next seq for a pane: one past its latest report for the SAME mission,
 * else 1 (a pane id is reused across missions). */
export function nextSeqEffect(
  paneId: string,
  missionFile: string | null,
  dir = reportDir(),
): Effect.Effect<number, never, HarnessRuntimeService> {
  return Effect.gen(function* () {
    const runtime = yield* HarnessRuntimeService;
    const latest = yield* runtime.latestReport(paneId, dir);
    const decodedSeq = latest && latest.mission_file === missionFile ? decodeInt(latest.seq) : null;
    return decodedSeq && Result.isSuccess(decodedSeq) ? decodedSeq.success + 1 : 1;
  });
}

export async function nextSeq(paneId: string, missionFile: string | null, dir = reportDir()): Promise<number> {
  return Effect.runPromise(nextSeqEffect(paneId, missionFile, dir).pipe(Effect.provide(harnessRuntimeLive)));
}

/** Write a harness report with vulpine-report's writer (the 0600 pane file, its
 * history, the by-mission log) plus the courtesy room line. */
export function saveHarnessReportEffect(
  report: HarnessReport,
  dir = reportDir(),
  roomPath = roomFile(),
): Effect.Effect<{ latest: string; room: "posted" | "not_posted" }, HarnessReportError, HarnessRuntimeService> {
  return Effect.gen(function* () {
    const stem = reportFileStem(report.pane_id);
    if (!stem) {
      return yield* Effect.fail(new HarnessReportError({ code: "invalid_pane_id", message: `not a pane id: ${report.pane_id}` }));
    }
    const runtime = yield* HarnessRuntimeService;
    const written = yield* runtime.writeReport(dir, stem, report);
    const row = { ...roomRowForReport(report as never), from: `${report.agent}:${report.pane_id}` };
    const room = yield* runtime.appendRoom(roomPath, row);
    return { latest: written.latest, room };
  });
}

export function saveHarnessReport(report: HarnessReport, dir = reportDir(), roomPath = roomFile()): Promise<{ latest: string; room: "posted" | "not_posted" }> {
  return runReportEffectOrThrow(saveHarnessReportEffect(report, dir, roomPath).pipe(Effect.provide(harnessRuntimeLive)));
}

/** Validate then build: the refusal text an agent sees, or the report. */
export function acceptReportEffect(
  params: unknown,
  ctx: HarnessContext,
): Effect.Effect<HarnessReport, HarnessReportError, HarnessRuntimeService | ReportStoreService> {
  return Effect.gen(function* () {
    yield* validateReportInputEffect(params).pipe(
      Effect.mapError((err) => new HarnessReportError({ code: "invalid_report", message: err.message })),
    );
    return yield* harnessReportEffect(params, ctx);
  });
}

export async function acceptReport(params: unknown, ctx: HarnessContext): Promise<{ ok: true; report: HarnessReport } | { ok: false; error: string }> {
  const outcome = await Effect.runPromise(Effect.result(acceptReportEffect(params, ctx).pipe(Effect.provide(harnessLiveLayer))));
  return Result.isSuccess(outcome) ? { ok: true, report: outcome.success } : { ok: false, error: outcome.failure.message };
}
