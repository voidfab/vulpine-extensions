// Run evidence for Claude Code and Codex: each Bash call or file edit becomes one JSON line (never its output), and the
// report carries the edits and the checks that ran.

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { constants as fsConstants, promises as fs } from "node:fs";
import path from "node:path";
import {
  type CheckRecord,
  classifyToolResult,
  emptyEvidence,
  enabled,
  evidenceRecord,
  readRegularTextBounded,
  recordOutcome,
  reportFileStem,
  type RunEvidenceRecord,
  stageMissionFromEnv,
  stateRoot,
  type ToolOutcome,
} from "./index.ts";

export const RUN_EVIDENCE_SCHEMA = "vulpine.run-evidence/v1";
/** A pane's spool stops growing here (a runaway loop); the report reads its tail. */
export const RUN_SPOOL_MAX_BYTES = 1024 * 1024;
const OUTPUT_TAIL_CHARS = 20_000;
const EDIT_TOOLS = new Set(["Write", "Edit", "MultiEdit", "NotebookEdit", "apply_patch"]);

const TestCountsSchema = Schema.Struct({
  runner: Schema.Literals(["cargo", "pytest", "bun", "jest"]),
  passed: Schema.Number,
  failed: Schema.Number,
  filtered: Schema.NullOr(Schema.Number),
  skipped: Schema.Number,
});

const CheckRecordSchema = Schema.Struct({
  call: Schema.String,
  passed: Schema.Boolean,
  command: Schema.optionalKey(Schema.String),
  exit_code: Schema.optionalKey(Schema.NullOr(Schema.Number)),
  verdict: Schema.optionalKey(Schema.Literals(["pass", "fail", "empty", "environmental"])),
  counts: Schema.optionalKey(Schema.NullOr(TestCountsSchema)),
  output_truncated: Schema.optionalKey(Schema.Boolean),
});

export const RunSpoolRowSchema = Schema.Struct({
  schema: Schema.Literal(RUN_EVIDENCE_SCHEMA),
  at: Schema.String,
  mission: Schema.NullOr(Schema.String),
  session: Schema.NullOr(Schema.String),
  outcome: Schema.Literals(["read", "mutation", "check-pass", "check-fail", "unknown"]),
  check: Schema.optionalKey(CheckRecordSchema),
});

export const ToolHookEventNameSchema = Schema.Literals(["PostToolUse", "PostToolUseFailure"]);
const PlainRecordSchema = Schema.Record(Schema.String, Schema.Unknown);
const RunSpoolRowFromJsonSchema = Schema.fromJsonString(RunSpoolRowSchema);
const UnknownFromJsonSchema = Schema.fromJsonString(Schema.Unknown);

export class ToolHookError extends Data.TaggedError("ToolHookError")<{
  readonly code: "invalid_json" | "spool_io" | "spool_full";
  readonly message: string;
}> {}

const decodeSpoolRowFromJson = Schema.decodeUnknownResult(RunSpoolRowFromJsonSchema);
const decodeUnknownFromJson = Schema.decodeUnknownResult(UnknownFromJsonSchema);
const decodeToolHookEventName = Schema.decodeUnknownResult(ToolHookEventNameSchema);
const decodePlainRecord = Schema.decodeUnknownResult(PlainRecordSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodeInt = Schema.decodeUnknownResult(Schema.Int);

export type RunSpoolRow = {
  schema: typeof RUN_EVIDENCE_SCHEMA;
  at: string;
  mission: string | null;
  session: string | null;
  outcome: ToolOutcome;
  check?: CheckRecord;
};

export function runSpoolDir(home: string): string {
  return path.join(stateRoot(home), "report-carrier", "run-evidence");
}

export function runSpoolFile(home: string, paneId: string): string | null {
  const stem = reportFileStem(paneId);
  return stem ? path.join(runSpoolDir(home), `${stem}.jsonl`) : null;
}

/** The exit code a failed call's `error` names (`Exit code 2`, `exited with code 2`); null when none. */
export function exitFromError(error: unknown): number | null {
  const decoded = decodeString(error);
  if (Result.isFailure(decoded)) return null;
  const m = /exit(?:ed with)? code:? (\d{1,3})\b/i.exec(decoded.success);
  return m ? Number(m[1]) : null;
}

function text(value: unknown): string {
  const decoded = decodeString(value);
  return Result.isSuccess(decoded) ? decoded.success : "";
}

const EXIT_LINE_RE = /(?:^|\n)\s*(?:Exit code:|Process exited with code)\s*(-?\d{1,3})\b/;

/** A PostToolUse `tool_response` as output text and the exit
 * code it states (null when it states none). Claude's Bash response is
 * {stdout, stderr} with no exit (it succeeded: a failure is
 * PostToolUseFailure); codex's may be a string or an object carrying
 * `exit_code` / `exitCode` and `output` / `aggregated_output` /
 * `formatted_output` / `stdout` + `stderr`. */
export function toolResponseResult(response: unknown): { output: string; exit: number | null } {
  const asText = decodeString(response);
  if (Result.isSuccess(asText)) {
    const m = EXIT_LINE_RE.exec(asText.success);
    return { output: asText.success, exit: m ? Number(m[1]) : null };
  }
  const rec = decodePlainRecord(response);
  if (Result.isFailure(rec)) return { output: "", exit: null };
  const obj = rec.success;
  const field = [obj.exit_code, obj.exitCode, obj.exit_status]
    .map((v) => decodeInt(v))
    .find((r) => Result.isSuccess(r));
  const body = [obj.output, obj.aggregated_output, obj.formatted_output]
    .map((v) => decodeString(v))
    .find((r) => Result.isSuccess(r) && r.success.length > 0);
  const output = body && Result.isSuccess(body) ? body.success : `${text(obj.stdout)}\n${text(obj.stderr)}`;
  if (field && Result.isSuccess(field)) return { output, exit: field.success };
  if (body === undefined) return { output, exit: null };
  const m = EXIT_LINE_RE.exec(output);
  return { output, exit: m ? Number(m[1]) : null };
}

/** codex's Bash `tool_input.command` may be an argv: a `<shell> -lc <script>` argv is its script, else the words joined. */
function commandOf(input: object): object {
  const c = Object.hasOwn(input, "command") ? Reflect.get(input, "command") : undefined;
  if (!Array.isArray(c)) return input;
  const words = c.map((w) => String(w));
  const script = words.length === 3 && /(?:^|\/)(?:ba|z)?sh$/.test(words[0]) && /^-l?c$/.test(words[1]) ? words[2] : words.join(" ");
  return { ...input, command: script };
}

/** The run a payload states: whether it failed and the output the readers see
 * (pi's bash tool ends a failed command's output with its exit line, so that
 * line is appended and the same readers apply). A PostToolUse
 * whose response states a non-zero exit failed (codex has no Failure event). */
function runOf(payload: any, event: string): { failed: boolean; output: string } {
  if (event === "PostToolUseFailure") {
    const exit = exitFromError(payload?.error);
    return { failed: true, output: `${text(payload?.error).slice(-OUTPUT_TAIL_CHARS)}${exit !== null ? `\nCommand exited with code ${exit}` : ""}` };
  }
  const { output, exit } = toolResponseResult(payload?.tool_response);
  const failed = exit !== null && exit !== 0;
  return { failed, output: `${output.slice(-OUTPUT_TAIL_CHARS)}${failed ? `\nCommand exited with code ${exit}` : ""}` };
}

/** The call's outcome: an edit is a mutation (null when it failed: nothing landed), a Bash call as pi classifies it. */
function outcomeOf(tool: string, input: object, run: { failed: boolean; output: string }): ToolOutcome | null {
  const plain = Object.fromEntries(Object.entries(input));
  if (EDIT_TOOLS.has(tool)) return run.failed ? null : classifyToolResult("write", plain, false);
  return tool === "Bash" ? classifyToolResult("bash", plain, run.failed, run.output) : null;
}

/** One PostToolUse / PostToolUseFailure payload as a spool row; null when it
 * contributes nothing (not a Bash call or an edit, a read, an unknown call). */
export function runRowFrom(payload: any, env: NodeJS.ProcessEnv, now: Date): RunSpoolRow | null {
  const event = decodeToolHookEventName(payload?.hook_event_name);
  if (Result.isFailure(event)) return null;
  const tool = text(payload?.tool_name);
  const rawInput = decodePlainRecord(payload?.tool_input);
  const raw: object = Result.isSuccess(rawInput) ? rawInput.success : {};
  const input = tool === "Bash" ? commandOf(raw) : raw;
  const run = runOf(payload, event.success);
  const outcome = outcomeOf(tool, input, run);
  if (outcome !== "mutation" && outcome !== "check-pass" && outcome !== "check-fail") return null;
  const one = emptyEvidence();
  recordOutcome(one, outcome, Object.fromEntries(Object.entries(input)), { output: run.output, isError: run.failed });
  const sessionDecoded = decodeString(payload?.session_id);
  return {
    schema: RUN_EVIDENCE_SCHEMA,
    at: now.toISOString(),
    mission: stageMissionFromEnv(env),
    session: Result.isSuccess(sessionDecoded) ? sessionDecoded.success.slice(0, 128) : null,
    outcome,
    ...(one.checks[0] ? { check: one.checks[0] } : {}),
  };
}

async function appendSpoolRowFs(file: string, row: RunSpoolRow): Promise<"recorded" | "skipped"> {
  await fs.mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  const handle = await fs.open(file, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_APPEND | fsConstants.O_NOFOLLOW, 0o600);
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || stat.size > RUN_SPOOL_MAX_BYTES) return "skipped";
    await handle.writeFile(`${JSON.stringify(row)}\n`, "utf8");
  } finally {
    await handle.close();
  }
  return "recorded";
}

async function readSpoolFs(file: string): Promise<string> {
  return (await readRegularTextBounded(file, RUN_SPOOL_MAX_BYTES * 2)) ?? "";
}

export class ToolSpoolService extends Context.Service<
  ToolSpoolService,
  {
    readonly appendRow: (file: string, row: RunSpoolRow) => Effect.Effect<"recorded" | "skipped", ToolHookError>;
    readonly readSpool: (file: string) => Effect.Effect<string, ToolHookError>;
    readonly missionMtimeMs: (mission: string) => Effect.Effect<number>;
  }
>()("vulpine/vulpine-report/ToolSpoolService") {}

export const toolSpoolLive: Layer.Layer<ToolSpoolService> = Layer.succeed(ToolSpoolService, {
  appendRow: (file, row) =>
    Effect.tryPromise({
      try: () => appendSpoolRowFs(file, row),
      catch: (error) => new ToolHookError({ code: "spool_io", message: error instanceof Error ? error.message : String(error) }),
    }),
  readSpool: (file) =>
    Effect.tryPromise({
      try: () => readSpoolFs(file),
      catch: (error) => new ToolHookError({ code: "spool_io", message: error instanceof Error ? error.message : String(error) }),
    }),
  missionMtimeMs: (mission) =>
    Effect.tryPromise({
      try: async () => {
        if (!mission || mission.includes("\0")) return 0;
        const stat = await fs.lstat(mission);
        return stat.isFile() ? stat.mtimeMs : 0;
      },
      catch: (error) => new ToolHookError({ code: "spool_io", message: error instanceof Error ? error.message : String(error) }),
    }).pipe(Effect.catch(() => Effect.succeed(0))),
});

export function recordToolRunEffect(
  stdin: string,
  env: NodeJS.ProcessEnv,
  deps: { home: string; now?: () => Date },
): Effect.Effect<"recorded" | "skipped", ToolHookError, ToolSpoolService> {
  return Effect.gen(function* () {
    if (!enabled(env)) return "skipped";
    const file = runSpoolFile(deps.home, String(env.HERDR_PANE_ID));
    if (!file) return "skipped";
    const decoded = decodeUnknownFromJson(stdin);
    if (Result.isFailure(decoded)) {
      return yield* Effect.fail(new ToolHookError({ code: "invalid_json", message: String(decoded.failure) }));
    }
    const row = runRowFrom(decoded.success, env, (deps.now ?? (() => new Date()))());
    if (!row) return "skipped";
    const spool = yield* ToolSpoolService;
    return yield* spool.appendRow(file, row);
  });
}

/** Record one tool event for this pane. Never throws; returns what it did. */
export async function recordToolRun(stdin: string, env: NodeJS.ProcessEnv, deps: { home: string; now?: () => Date }): Promise<"recorded" | "skipped"> {
  const outcome = await Effect.runPromise(Effect.result(recordToolRunEffect(stdin, env, deps).pipe(Effect.provide(toolSpoolLive))));
  return Result.isSuccess(outcome) ? outcome.success : "skipped";
}

function parseSpoolRowLine(line: string): RunSpoolRow | null {
  if (!line.trim()) return null;
  const decoded = decodeSpoolRowFromJson(line);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

function replaySpoolRows(raw: string, mission: string, missionMs: number): RunEvidenceRecord | null {
  const evidence = emptyEvidence();
  let rows = 0;
  for (const line of raw.split("\n")) {
    const row = parseSpoolRowLine(line);
    if (!row) continue;
    const ours = row.mission ? row.mission === mission : Date.parse(row.at) >= missionMs - 1_000;
    if (!ours) continue;
    rows += 1;
    if (row.outcome === "mutation") {
      evidence.mutations += 1;
      evidence.checks_before_mutation = evidence.checks.length;
    } else if ((row.outcome === "check-pass" || row.outcome === "check-fail") && row.check && typeof row.check.call === "string") {
      evidence.checks.push(row.check);
    }
  }
  return rows > 0 ? evidenceRecord(evidence) : null;
}

export function runEvidenceForEffect(
  home: string,
  paneId: string,
  mission: string | null,
): Effect.Effect<RunEvidenceRecord | null, never, ToolSpoolService> {
  return Effect.gen(function* () {
    if (!mission) return null;
    const file = runSpoolFile(home, paneId);
    if (!file) return null;
    const spool = yield* ToolSpoolService;
    const raw = yield* spool.readSpool(file).pipe(Effect.catch(() => Effect.succeed("")));
    if (!raw) return null;
    const missionMs = yield* spool.missionMtimeMs(mission);
    return replaySpoolRows(raw, mission, missionMs);
  });
}

/** The run evidence a report for `mission` carries: the pane's rows for that
 * mission (a row with no mission counts when written at or after the mission
 * file's time), replayed in order as vulpine-report's tool_result hook records
 * them. null when no row speaks for it. */
export async function runEvidenceFor(home: string, paneId: string, mission: string | null): Promise<RunEvidenceRecord | null> {
  return Effect.runPromise(runEvidenceForEffect(home, paneId, mission).pipe(Effect.provide(toolSpoolLive)));
}
