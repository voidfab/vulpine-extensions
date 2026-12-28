// The Stop hook for Claude Code and Codex: an agent that was started on a mission file ends its turn with a report.
// It passes in silence outside a herdr pane, without a mission, or once a report exists. Otherwise it takes a final
// `REPORT: {json}` line, or sends the agent back a bounded number of times, then writes a fallback report. The same
// program reads PostToolUse and PostToolUseFailure events (tool-hook.ts). It always exits 0.
//
//   node report-stop.mjs --agent claude|codex

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { randomBytes } from "node:crypto";
import { constants as fsConstants, promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { ContextBandService, contextBandLive, HOOK_OUTPUT_CAP_CHARS, jsonlRows } from "./context-band.ts";
import {
  acceptReportEffect,
  ancestorArgs,
  type HarnessKind,
  HarnessRuntimeService,
  harnessRuntimeLive,
  isEntryModule,
  kindArg,
  missionFromTexts,
  nextSeqEffect,
  reportLineFrom,
  saveHarnessReportEffect,
} from "./harness.ts";
import {
  enabled,
  goalFileForMission,
  parseReportReminders,
  readRegularTextBounded,
  reportDir,
  reportFileStem,
  ReportStoreService,
  reportStoreLive,
  roomFile,
  stageMissionFromEnv,
  stateRoot,
  SUMMARY_MAX_CHARS,
} from "./index.ts";
import { recordToolRun } from "./tool-hook.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

export const MAX_STOP_BLOCKS = 2;
/** The fallback summary's bound. */
export const FALLBACK_SUMMARY_CHARS = 300;
export const MAX_STOP_TEXT_BYTES = 1024 * 1024;
export const MAX_STOP_STDIN_BYTES = 1 << 20;
const HEAD_BYTES = 256 * 1024;
const TAIL_BYTES = 1024 * 1024;
/** How much of the transcript's tail the context band reads (the region since the last compaction). */
const ADVISORY_TAIL_BYTES = 8 * TAIL_BYTES;
/** A validator refusal quoted in a block reason is cut here, so the reason stays under the hook-output cap. */
export const REFUSAL_MAX_CHARS = 2_000;

export type StopDeps = {
  home?: string;
  reportDir?: string;
  /** Where the health file and the block counters live. */
  stateDir?: string;
  roomFile?: string;
  parentArgs?: () => Promise<string[]>;
  now?: () => Date;
};

export const StopActionSchema = Schema.Literals(["skip", "allow", "report", "block", "fallback"]);
export type StopAction = typeof StopActionSchema.Type;
export const StopVerdictSchema = Schema.Struct({
  stdout: Schema.String,
  action: StopActionSchema,
  detail: Schema.String,
});
export type StopVerdict = typeof StopVerdictSchema.Type;

export class StopHookError extends Data.TaggedError("StopHookError")<{
  readonly code: "io_failed" | "report_failed";
  readonly message: string;
}> {}

const STOP_CONTROL_RE = new RegExp(`[${String.fromCharCode(0x00)}-${String.fromCharCode(0x1f)}${String.fromCharCode(0x7f)}]`);
const StopPayloadSchema = Schema.Struct({
  hook_event_name: Schema.optionalKey(Schema.Unknown),
  transcript_path: Schema.optionalKey(Schema.Unknown),
  last_assistant_message: Schema.optionalKey(Schema.Unknown),
  cwd: Schema.optionalKey(Schema.Unknown),
  stop_hook_active: Schema.optionalKey(Schema.Unknown),
  session_id: Schema.optionalKey(Schema.Unknown),
});
type StopPayload = typeof StopPayloadSchema.Type;
const StopPayloadFromJsonSchema = Schema.fromJsonString(StopPayloadSchema);
const PlainRecordSchema = Schema.Record(Schema.String, Schema.Unknown);
type StopRow = typeof PlainRecordSchema.Type;
const BlockCounterFromJsonSchema = Schema.fromJsonString(
  Schema.Struct({
    mission: Schema.String,
    count: Schema.Int.check(Schema.makeFilter((n) => n >= 0)),
  }),
);
const ToolEventEnvelopeFromJsonSchema = Schema.fromJsonString(
  Schema.Struct({
    hook_event_name: Schema.Literals(["PostToolUse", "PostToolUseFailure"]),
  }),
);
const ValidTranscriptPathSchema = Schema.String.check(
  Schema.makeFilter((p) => p.length > 0 && path.isAbsolute(p) && !STOP_CONTROL_RE.test(p) && !p.split("/").includes("..")),
);

const decodePlainRecord = Schema.decodeUnknownResult(PlainRecordSchema);
const decodeStopPayloadFromJson = Schema.decodeUnknownResult(StopPayloadFromJsonSchema);
const decodeBlockCounterFromJson = Schema.decodeUnknownResult(BlockCounterFromJsonSchema);
const decodeToolEventEnvelopeFromJson = Schema.decodeUnknownResult(ToolEventEnvelopeFromJsonSchema);
const decodeValidTranscriptPath = Schema.decodeUnknownResult(ValidTranscriptPathSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);

export class StopHookRuntimeService extends Context.Service<
  StopHookRuntimeService,
  {
    readonly readSlice: (file: string, from: "head" | "tail", bytes: number) => Effect.Effect<string>;
    readonly readTextOptional: (file: string) => Effect.Effect<string | null>;
    readonly statMtimeMs: (file: string) => Effect.Effect<number>;
    readonly writeJson: (file: string, value: unknown) => Effect.Effect<void, StopHookError>;
    readonly parentArgs: () => Effect.Effect<string[]>;
    readonly now: () => Effect.Effect<Date>;
  }
>()("vulpine/vulpine-report/StopHookRuntimeService") {}

export function stopHookRuntimeLive(deps: StopDeps = {}): Layer.Layer<StopHookRuntimeService> {
  return Layer.succeed(StopHookRuntimeService, {
    readSlice: (file, from, bytes) => Effect.promise(() => readSlice(file, from, bytes)),
    readTextOptional: (file) => Effect.promise(() => readRegularTextBounded(file, MAX_STOP_TEXT_BYTES)),
    statMtimeMs: (file) => Effect.promise(() => statRegularMtimeMs(file)),
    writeJson: (file, value) =>
      Effect.tryPromise({
        try: () => writeJson(file, value),
        catch: (error) => new StopHookError({ code: "io_failed", message: error instanceof Error ? error.message : String(error) }),
      }),
    parentArgs: () => Effect.promise(() => hookBestEffort(() => (deps.parentArgs ?? (() => ancestorArgs()))(), [])),
    now: () => Effect.sync(() => (deps.now ?? (() => new Date()))()),
  });
}

export function carrierStateDir(home: string): string {
  return path.join(stateRoot(home), "report-carrier");
}

async function hookBestEffort<T>(run: () => Promise<T>, fallback: T): Promise<T> {
  try {
    return await run();
  } catch {
    return fallback;
  }
}

async function statRegularMtimeMs(file: string): Promise<number> {
  if (!file || file.includes("\0")) return 0;
  return hookBestEffort(async () => {
    const stat = await fs.lstat(file);
    return stat.isFile() ? stat.mtimeMs : 0;
  }, 0);
}

async function readSlice(file: string, from: "head" | "tail", bytes: number): Promise<string> {
  if (!file || file.includes("\0") || !Number.isFinite(bytes) || bytes <= 0) return "";
  let handle: fs.FileHandle | null = null;
  try {
    handle = await fs.open(file, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK);
    const stat = await handle.stat();
    if (!stat.isFile()) return "";
    const size = stat.size;
    const length = Math.min(size, Math.floor(bytes));
    const start = from === "head" ? 0 : size - length;
    const buffer = Buffer.alloc(length);
    await handle.read(buffer, 0, length, start);
    return buffer.toString("utf8");
  } catch {
    return "";
  } finally {
    if (handle) await hookBestEffort(() => handle!.close(), undefined);
  }
}

const rows = jsonlRows;

/** The newest assistant text in a Claude Code or codex transcript tail. */
const asRec = (v: unknown): StopRow | null => {
  const decoded = decodePlainRecord(v);
  return Result.isSuccess(decoded) ? decoded.success : null;
};

export function lastAssistantText(tail: string): string {
  const all = rows(tail);
  for (let i = all.length - 1; i >= 0; i -= 1) {
    const row = all[i];
    if (row?.type === "assistant" && row.isSidechain !== true) {
      const content = asRec(row.message)?.content;
      const contentText = decodeString(content);
      const texts = Result.isSuccess(contentText)
        ? [contentText.success]
        : Array.isArray(content)
          ? content
              .map(asRec)
              .filter((b): b is StopRow => b !== null && b.type === "text" && Result.isSuccess(decodeString(b.text)))
              .map((b) => String(b.text))
          : [];
      if (texts.join("").trim()) return texts.join("\n\n");
    }
    const p = asRec(row?.payload);
    if (row?.type === "response_item" && p?.type === "message" && p.role === "assistant" && Array.isArray(p.content)) {
      const texts = p.content
        .map(asRec)
        .filter((b): b is StopRow => b !== null && (b.type === "output_text" || b.type === "text") && Result.isSuccess(decodeString(b.text)))
        .map((b) => String(b.text));
      if (texts.join("").trim()) return texts.join("\n\n");
    }
  }
  return "";
}

/** Human messages typed into the session after the mission pointer: Claude
 * Code's string-content user lines (not meta, not tool results) and codex's
 * user_message events, minus the first (the pointer itself). */
export function interjectedCount(transcript: string): number {
  let count = 0;
  for (const row of rows(transcript)) {
    if (row?.type === "user" && row.isMeta !== true && row.isSidechain !== true && Result.isSuccess(decodeString(asRec(row.message)?.content))) count += 1;
    else if (row?.type === "event_msg" && asRec(row.payload)?.type === "user_message") count += 1;
  }
  return Math.max(0, count - 1);
}

function oneLine(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** The fallback report's parameters from the final message. */
export function fallbackParams(kind: HarnessKind, finalText: string, evidence: string): JsonRecord {
  const prose = oneLine(finalText.split(/\r?\n/).filter((l) => !/^\s*REPORT:/.test(l)).join(" "));
  const word = (/([A-Za-z]+)\W*$/.exec(prose)?.[1] ?? "").toLowerCase();
  const status = word === "done" ? "done" : word === "blocked" ? "blocked" : "incomplete";
  const cut = prose.length > FALLBACK_SUMMARY_CHARS ? `${prose.slice(0, FALLBACK_SUMMARY_CHARS - 1)}…` : prose;
  const bare = /^(done|ok|finished|complete|completed|blocked)\.?$/i.test(cut);
  const summary = cut && !bare ? cut : `the ${kind} agent ended its turn saying ${word || "nothing"} without calling submit_task_report`;
  return {
    status,
    summary: summary.slice(0, SUMMARY_MAX_CHARS),
    evidence: [{ kind: "manual-notes", text: evidence }],
    ...(status === "blocked" ? { blocked_on: "what the agent's final message says (it ended without submit_task_report)" } : {}),
  };
}

export function blockReason(refusal: string | null): string {
  const quoted = refusal && refusal.length > REFUSAL_MAX_CHARS ? `${refusal.slice(0, REFUSAL_MAX_CHARS - 1)}…` : refusal;
  const head = quoted ? `Your REPORT: line was refused (${quoted}). ` : "Before you stop: this is a dispatched stage and it has not reported. ";
  return (
    head +
    "Call the submit_task_report tool once (status done with evidence, blocked with blocked_on, or incomplete; a one or two sentence summary; a review adds verdict ACCEPT or REVISE). " +
    'If that tool is not available, end your final message with ONE line: REPORT: {"status":"done","summary":"what you did","evidence":[{"kind":"tests-run","text":"what ran and its result"}]}'
  );
}

/** The block decision on stdout: the reason, then the context-band advisory when one is due. */
export function blockOutput(refusal: string | null, advisory: string | null): string {
  const reason = advisory ? `${blockReason(refusal)}\n\n${advisory}` : blockReason(refusal);
  return JSON.stringify({ decision: "block", reason: reason.slice(0, HOOK_OUTPUT_CAP_CHARS - 1) });
}

async function writeJson(file: string, value: unknown): Promise<void> {
  await fs.mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const tmp = `${file}.${process.pid}.${randomBytes(8).toString("hex")}.tmp`;
  const handle = await fs.open(tmp, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW, 0o600);
  let closed = false;
  try {
    await handle.chmod(0o600);
    await handle.writeFile(`${JSON.stringify(value)}\n`, "utf8");
    await handle.close();
    closed = true;
    await fs.rename(tmp, file);
  } catch (error) {
    if (!closed) await hookBestEffort(() => handle.close(), undefined);
    await hookBestEffort(() => fs.rm(tmp, { force: true }), undefined);
    throw error;
  }
}

type Outcome = { verdict: StopVerdict; error?: string | null; band?: number | null };
const outcome = (action: StopAction, detail: string, stdout = "", error: string | null = null, band: number | null = null): Outcome => ({ verdict: { stdout, action, detail }, error, band });

/** The payload of a Stop (null for anything else) and the event name it gave. */
function stopPayload(stdin: string): { payload: StopPayload | null; event: string } {
  if (Buffer.byteLength(stdin, "utf8") > MAX_STOP_STDIN_BYTES) return { payload: null, event: "" };
  const parsed = decodeStopPayloadFromJson(stdin);
  if (Result.isFailure(parsed)) return { payload: null, event: "" };
  const payload = parsed.success;
  const decodedEvent = Object.hasOwn(payload, "hook_event_name") ? decodeString(payload.hook_event_name) : null;
  const event = decodedEvent && Result.isSuccess(decodedEvent) ? decodedEvent.success : "Stop";
  return { payload: event === "Stop" ? payload : null, event };
}

function validTranscriptPath(rawTranscript: unknown): string | null {
  const decoded = decodeValidTranscriptPath(rawTranscript);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

/** The transcript path and the staged mission its head (else the pane env the
 * launcher set; else an ancestor's argv) points at. */
function stagedMissionEffect(
  payload: StopPayload,
  env: NodeJS.ProcessEnv,
): Effect.Effect<{ transcript: string | null; mission: string | null }, never, StopHookRuntimeService> {
  return Effect.gen(function* () {
    const runtime = yield* StopHookRuntimeService;
    const transcript = validTranscriptPath(payload.transcript_path);
    const fromHead = missionFromTexts([transcript ? yield* runtime.readSlice(transcript, "head", HEAD_BYTES) : ""]);
    if (fromHead) return { transcript, mission: fromHead };
    const fromEnv = stageMissionFromEnv(env);
    if (fromEnv) return { transcript, mission: fromEnv };
    return { transcript, mission: missionFromTexts(yield* runtime.parentArgs()) };
  });
}

/** A report for THIS mission at or after the mission file's time is already there. */
function reportedAlreadyEffect(
  paneId: string,
  mission: string,
  dir: string,
): Effect.Effect<boolean, never, StopHookRuntimeService | HarnessRuntimeService> {
  return Effect.gen(function* () {
    const runtime = yield* StopHookRuntimeService;
    const harness = yield* HarnessRuntimeService;
    const missionMs = yield* runtime.statMtimeMs(mission);
    const latest = yield* harness.latestReport(paneId, dir);
    return !!latest && latest.mission_file === mission && Date.parse(String(latest.at)) >= missionMs - 1_000;
  });
}

function finalMessageEffect(
  payload: StopPayload,
  transcript: string | null,
): Effect.Effect<string, never, StopHookRuntimeService> {
  return Effect.gen(function* () {
    const givenDecoded = decodeString(payload.last_assistant_message);
    const given = Result.isSuccess(givenDecoded) ? givenDecoded.success : "";
    if (given.trim()) return given;
    if (!transcript) return "";
    const runtime = yield* StopHookRuntimeService;
    return lastAssistantText(yield* runtime.readSlice(transcript, "tail", TAIL_BYTES));
  });
}

/** The blocks this mission allows — the record's
 * `report_reminders` (0 to 3) from the goal sidecar beside the mission, else
 * the mission's `Report reminders:` line; MAX_STOP_BLOCKS when neither names one. */
export function stopBlockBudgetEffect(mission: string): Effect.Effect<number, never, StopHookRuntimeService> {
  return Effect.gen(function* () {
    const runtime = yield* StopHookRuntimeService;
    const goalFile = goalFileForMission(mission);
    const [goalRaw, missionRaw] = yield* Effect.all(
      [goalFile ? runtime.readTextOptional(goalFile) : Effect.succeed(null), runtime.readTextOptional(mission)],
      { concurrency: "unbounded" },
    );
    return parseReportReminders(goalRaw, missionRaw) ?? MAX_STOP_BLOCKS;
  });
}

export async function stopBlockBudget(mission: string): Promise<number> {
  return Effect.runPromise(stopBlockBudgetEffect(mission).pipe(Effect.provide(stopHookRuntimeLive())));
}

function parseBlockCount(raw: string | null, mission: string): number {
  if (!raw) return 0;
  const decoded = decodeBlockCounterFromJson(raw);
  return Result.isSuccess(decoded) && decoded.success.mission === mission ? decoded.success.count : 0;
}

/** Count one more block for this pane and mission; false when the budget is
 * spent or the harness's loop guard (stop_hook_active) is up. */
function takeBlockEffect(
  state: string,
  paneId: string,
  mission: string,
  now: Date,
  active: boolean,
  budget: number,
): Effect.Effect<boolean, StopHookError, StopHookRuntimeService> {
  return Effect.gen(function* () {
    if (active) return false;
    const stem = reportFileStem(paneId);
    if (!stem) return false;
    const runtime = yield* StopHookRuntimeService;
    const counter = path.join(state, "blocks", `${stem}.json`);
    const count = parseBlockCount(yield* runtime.readTextOptional(counter), mission);
    if (count >= budget) return false;
    yield* runtime.writeJson(counter, { mission, count: count + 1, at: now.toISOString() });
    return true;
  });
}

function fallbackNotesEffect(transcript: string | null): Effect.Effect<string, never, StopHookRuntimeService> {
  return Effect.gen(function* () {
    const runtime = yield* StopHookRuntimeService;
    const whole = transcript ? yield* runtime.readSlice(transcript, "head", 16 * TAIL_BYTES) : "";
    return `stop hook: the agent ended without submit_task_report; transcript ${transcript ?? "none"}; interjected ${interjectedCount(whole)}`.slice(0, 600);
  });
}

function adviseEffect(
  kind: HarnessKind,
  stopHookActive: boolean,
  transcript: string | null,
  asContext: boolean,
  env: NodeJS.ProcessEnv,
): Effect.Effect<{ readonly band: number; readonly text: string; readonly output: string } | null, never, StopHookRuntimeService | ContextBandService> {
  return Effect.gen(function* () {
    if (!(kind === "claude" || (kind === "codex" && !asContext)) || stopHookActive || !transcript) return null;
    const runtime = yield* StopHookRuntimeService;
    const bands = yield* ContextBandService;
    const tail = yield* runtime.readSlice(transcript, "tail", ADVISORY_TAIL_BYTES);
    const advisory = yield* bands.evaluate(tail, env, kind).pipe(Effect.catch(() => Effect.succeed(null)));
    if (!advisory) return null;
    const output = asContext ? yield* bands.formatOutput(advisory) : "";
    return { band: advisory.band, text: advisory.text, output };
  });
}

/** Steps 2-5 of the header, for a Stop in a pane. */
function decideEffect(
  payload: StopPayload,
  paneId: string,
  kind: HarnessKind,
  home: string,
  state: string,
  now: Date,
  deps: StopDeps,
  env: NodeJS.ProcessEnv,
): Effect.Effect<Outcome, StopHookError, StopHookRuntimeService | HarnessRuntimeService | ReportStoreService | ContextBandService> {
  return Effect.gen(function* () {
    const { transcript, mission } = yield* stagedMissionEffect(payload, env);
    if (!mission) return outcome("skip", "no_mission");
    const active = payload.stop_hook_active === true;
    const dir = deps.reportDir ?? reportDir(home);
    if (yield* reportedAlreadyEffect(paneId, mission, dir)) {
      const advisory = yield* adviseEffect(kind, active, transcript, true, env);
      return advisory ? outcome("allow", "reported", advisory.output, null, advisory.band) : outcome("allow", "reported");
    }
    const finalText = yield* finalMessageEffect(payload, transcript);
    const decodedCwd = decodeString(payload.cwd);
    const cwd = Result.isSuccess(decodedCwd) && path.isAbsolute(decodedCwd.success) ? decodedCwd.success : process.cwd();
    const seq = yield* nextSeqEffect(paneId, mission, dir);
    const ctx = { kind, carrier: "stop-hook" as const, pane_id: paneId, cwd, mission_file: mission, session_path: transcript, seq, home };
    const room = deps.roomFile ?? roomFile(home);
    const line = reportLineFrom(finalText);
    const lineResult = line
      ? yield* acceptReportEffect(line, ctx).pipe(
          Effect.map((report) => ({ ok: true as const, report })),
          Effect.catch((err) => Effect.succeed({ ok: false as const, error: err.message })),
        )
      : null;
    if (lineResult?.ok) {
      yield* saveHarnessReportEffect(lineResult.report, dir, room).pipe(
        Effect.mapError((err) => new StopHookError({ code: "report_failed", message: err.message })),
      );
      return outcome("report", "report_line");
    }
    const refusal = lineResult && !lineResult.ok ? lineResult.error : null;
    const budget = yield* stopBlockBudgetEffect(mission);
    if (yield* takeBlockEffect(state, paneId, mission, now, active, budget)) {
      const advisory = yield* adviseEffect(kind, active, transcript, false, env);
      return outcome("block", refusal ? "report_line_refused" : "no_report", blockOutput(refusal, advisory?.text ?? null), null, advisory?.band ?? null);
    }
    const notes = yield* fallbackNotesEffect(transcript);
    const fallbackResult = yield* acceptReportEffect(fallbackParams(kind, finalText, notes), ctx).pipe(
      Effect.map((report) => ({ ok: true as const, report })),
      Effect.catch((err) => Effect.succeed({ ok: false as const, error: err.message })),
    );
    if (!fallbackResult.ok) return outcome("skip", "fallback_refused", "", fallbackResult.error);
    yield* saveHarnessReportEffect(fallbackResult.report, dir, room).pipe(
      Effect.mapError((err) => new StopHookError({ code: "report_failed", message: err.message })),
    );
    return outcome("fallback", fallbackResult.report.status);
  });
}

export function judgeStopEffect(
  stdin: string,
  env: NodeJS.ProcessEnv,
  kind: HarnessKind,
  deps: StopDeps = {},
): Effect.Effect<StopVerdict, never, StopHookRuntimeService | HarnessRuntimeService | ReportStoreService | ContextBandService> {
  return Effect.gen(function* () {
    const runtime = yield* StopHookRuntimeService;
    const home = deps.home ?? (env.HOME || os.homedir());
    const state = deps.stateDir ?? carrierStateDir(home);
    const now = yield* runtime.now();
    const paneId = String(env.HERDR_PANE_ID ?? "");
    const parsed = enabled(env) ? stopPayload(stdin) : null;
    const event = parsed?.event ?? "";
    let result: Outcome;
    if (!parsed) result = outcome("skip", "not_in_pane");
    else if (!parsed.payload) result = outcome("skip", parsed.event ? "not_stop" : "not_json");
    else {
      result = yield* decideEffect(parsed.payload, paneId, kind, home, state, now, deps, env).pipe(
        Effect.catch((err) => Effect.succeed(outcome("skip", "error", "", err._tag))),
      );
    }
    const { action, detail } = result.verdict;
    const health = {
      agent: kind,
      last_seen: now.toISOString(),
      last_event: event || null,
      last_action: action,
      detail,
      pane_id: paneId || null,
      error: result.error ?? null,
      context_band: result.band ?? null,
    };
    yield* runtime.writeJson(path.join(state, `${kind}-stop-health.json`), health).pipe(Effect.ignore);
    return result.verdict;
  });
}

/** Judge one Stop payload. Never throws; every failure is a silent pass. */
export async function judgeStop(stdin: string, env: NodeJS.ProcessEnv, kind: HarnessKind, deps: StopDeps = {}): Promise<StopVerdict> {
  const layer = Layer.mergeAll(stopHookRuntimeLive(deps), contextBandLive, harnessRuntimeLive, reportStoreLive);
  return Effect.runPromise(judgeStopEffect(stdin, env, kind, deps).pipe(Effect.provide(layer)));
}

async function main(): Promise<void> {
  const kind = kindArg("--agent") ?? "claude";
  const chunks: Buffer[] = [];
  let size = 0;
  for await (const chunk of process.stdin) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk), "utf8");
    size += buf.length;
    if (size > MAX_STOP_STDIN_BYTES) return; // a runaway payload is dropped
    chunks.push(buf);
  }
  const stdin = Buffer.concat(chunks).toString("utf8");
  if (isToolEvent(stdin)) {
    await recordToolRun(stdin, process.env, { home: process.env.HOME || os.homedir() });
    return;
  }
  const verdict = await judgeStop(stdin, process.env, kind);
  if (verdict.stdout) process.stdout.write(`${verdict.stdout}\n`);
}

/** A PostToolUse or PostToolUseFailure payload (the run spool's), not a Stop. */
export function isToolEvent(stdin: string): boolean {
  return Result.isSuccess(decodeToolEventEnvelopeFromJson(stdin));
}

if (isEntryModule(import.meta.url)) {
  await hookBestEffort(() => main(), undefined);
  process.exitCode = 0;
}
