// What a tool call proves: a read, a change, a check that passed or a check that failed. CHECK_COMMAND is
// ported from pi-warden's src/done.ts and extended (MIT, see LICENSE-pi-warden).

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { createHash } from "node:crypto";
import { bashWritesFiles } from "./index.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

export const TOOL_EVIDENCE_KINDS = ["read", "mutation", "check-pass", "check-fail", "unknown"] as const;
export type ToolEvidenceKind = (typeof TOOL_EVIDENCE_KINDS)[number];
export const ToolEvidenceKindSchema = Schema.Literals(TOOL_EVIDENCE_KINDS);

export const CHECK_COMMAND =
  /\b(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|check|lint|typecheck|build|verify|ci)(?::[\w-]+)?\b|(?:npx|pnpm|bunx)\s+(?:tsc|jest|vitest|mocha|eslint|biome|prettier\s+--check)\b|pytest|jest|vitest|mocha|tsc|eslint|biome\s+check|ruff|mypy|flake8|pylint|black\s+--check|cargo\s+(?:test|check|build|clippy)|go\s+(?:test|vet|build)|make\s+(?:test|check|lint|build)|mvn\s+(?:test|verify)|gradle\w*\s+(?:test|check|build)|dotnet\s+(?:test|build)|node\s+--test|deno\s+(?:test|check|lint)|rspec|rake\s+test|mix\s+test|phpunit|swift\s+(?:test|build)|xcodebuild\s+test|ctest|zig\s+(?:test|build)|just\s+(?:test|check|lint|qa-selftest))\b/;

const READ_TOOLS = new Set(["read", "grep", "find", "ls", "glob", "view"]);
const MUTATION_TOOLS = new Set(["write", "edit", "multiedit", "notebookedit", "apply_patch"]);
const SHELL_TOOLS = new Set(["bash", "shell", "run_command"]);
const READ_ONLY_COMMAND =
  /^\s*(?:cat|head|tail|less|ls|find|grep|rg|ugrep|git\s+(?:status|log|diff|show|branch)|wc|stat|file|which|echo|pwd|env|printenv|sed\s+-n|jq|du|df)\b/;

export type ToolCallEvent = {
  readonly toolName?: string;
  readonly tool?: string;
  readonly input?: Readonly<JsonRecord>;
  readonly command?: string;
  readonly isError?: boolean;
  readonly failed?: boolean;
  readonly exitCode?: number | null;
  readonly output?: string;
  readonly outputTail?: string;
};

export const CheckSummaryEntrySchema = Schema.Struct({
  command: Schema.String,
  kind: Schema.Literals(["check-pass", "check-fail"]),
  summary: Schema.NullOr(Schema.String),
});
export type CheckSummaryEntry = typeof CheckSummaryEntrySchema.Type;

export const RunEvidenceSchema = Schema.Struct({
  verified_done: Schema.Boolean,
  reads: Schema.Int,
  mutations: Schema.Int,
  checks_passed: Schema.Int,
  checks_failed: Schema.Int,
  unverified_mutations_after_last_check: Schema.Int,
  check_summaries: Schema.Array(CheckSummaryEntrySchema),
  evidence_sha256: Schema.String,
  judge_mode: Schema.Literal("annotate_only"),
});
export type RunEvidence = typeof RunEvidenceSchema.Type;

export class VerifiedDoneError extends Data.TaggedError("VerifiedDoneError")<{
  readonly code: "invalid_event";
  readonly message: string;
}> {}

const ToolCallEventSchema = Schema.Struct({
  toolName: Schema.optionalKey(Schema.Unknown),
  tool: Schema.optionalKey(Schema.Unknown),
  input: Schema.optionalKey(Schema.Unknown),
  command: Schema.optionalKey(Schema.Unknown),
  isError: Schema.optionalKey(Schema.Unknown),
  failed: Schema.optionalKey(Schema.Unknown),
  exitCode: Schema.optionalKey(Schema.Unknown),
  output: Schema.optionalKey(Schema.Unknown),
  outputTail: Schema.optionalKey(Schema.Unknown),
});
type DecodedToolCallEvent = typeof ToolCallEventSchema.Type;
const InputCommandSchema = Schema.Struct({
  command: Schema.optionalKey(Schema.String),
});
const decodeToolCallEvent = Schema.decodeUnknownResult(ToolCallEventSchema);
const decodeInputCommand = Schema.decodeUnknownResult(InputCommandSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodeNumber = Schema.decodeUnknownResult(Schema.Number);

const SUMMARY_TAIL_CHARS = 8000;

function parseCheckOutput(outputTail: string): { readonly outcome: "pass" | "fail" | undefined; readonly line: string | null } {
  const tail = outputTail.slice(-SUMMARY_TAIL_CHARS);
  const failRules: readonly RegExp[] = [
    /\u2139\s*fail\s+[1-9]\d*\b/,
    /^\s*[1-9]\d*\s+fail\b/m,
    /\b\d+\s+pass\s*[/,|]\s*[1-9]\d*\s+fail\b/i,
    /^=+[^\n]*\b[1-9]\d*\s+(?:failed|errors?)\b[^\n]*in\s+[\d.]+s/m,
    /\b\d+\s+passed\s*[/,|]\s*[1-9]\d*\s+(?:failed|errors?)\b/i,
    /^test result:\s*FAILED\.[^\n]*/m,
    /^test result:[^\n]*\b[1-9]\d*\s+failed\b[^\n]*/m,
    /^Tests:\s+[^\n]*\b[1-9]\d*\s+failed\b[^\n]*/m,
    /^FAIL(?:\s+\S+|\t)[^\n]*/m,
    /\berror TS\d{4}:[^\n]*/,
    /^Found\s+[1-9]\d*\s+errors?\b[^\n]*/m,
    /^.+?:\d+:\d+:\s+[A-Z]{1,4}\d{3,4}\b[^\n]*/m,
    /^error(?:\[E\d+\])?:\s+[^\n]*/m,
  ];
  for (const re of failRules) {
    const m = re.exec(tail);
    if (m) return { outcome: "fail", line: m[0].trim() };
  }

  const bunMulti = /^\s*(\d+)\s+pass\b/m.exec(tail);
  const bunMultiFail = /^\s*0\s+fail\b/m.exec(tail);
  if (bunMulti && bunMultiFail) return { outcome: "pass", line: `${bunMulti[1]} pass / 0 fail` };

  const passRules: readonly RegExp[] = [
    /\u2139\s*fail\s+0\b/,
    /\b\d+\s+pass\s*[/,|]\s*0\s+fail\b/i,
    /^=+[^\n]*\b\d+\s+passed\b[^\n]*in\s+[\d.]+s[^\n]*=*$/m,
    /\b\d+\s+passed\s*[/,|]\s*0\s+failed\b/i,
    /^test result:\s*ok\.\s*\d+\s+passed;\s*0\s+failed;[^\n]*/m,
    /^Tests:\s+(?:\d+\s+passed,\s*)?\d+\s+total\b[^\n]*/m,
    /^ok\s+\S+\s+[\d.]+s$/m,
    /^All checks passed!\s*$/m,
  ];
  for (const re of passRules) {
    const m = re.exec(tail);
    if (m) return { outcome: "pass", line: m[0].trim() };
  }

  return { outcome: undefined, line: null };
}

/** Parse test/typecheck/linter runner summaries; any failure signal returns "fail". */
export function checkSummary(outputTail: string): "pass" | "fail" | undefined {
  return parseCheckOutput(outputTail).outcome;
}

function asString(value: unknown): string | null {
  const decoded = decodeString(value);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

function eventCommand(event: DecodedToolCallEvent): string {
  const direct = asString(event.command);
  if (direct !== null) return direct;
  const input = decodeInputCommand(event.input);
  if (Result.isSuccess(input) && input.success.command !== undefined) return input.success.command;
  return "";
}

function eventOutputTail(event: DecodedToolCallEvent): string {
  return asString(event.outputTail) ?? asString(event.output) ?? "";
}

function resolveCheckOutcome(event: DecodedToolCallEvent, summary: "pass" | "fail" | undefined): "check-pass" | "check-fail" {
  if (summary === "fail") return "check-fail";
  if (event.isError === true || event.failed === true) return "check-fail";
  const exitCode = decodeNumber(event.exitCode);
  if (Result.isSuccess(exitCode)) return exitCode.success === 0 ? "check-pass" : "check-fail";
  if (event.exitCode === null) return summary === "pass" ? "check-pass" : "check-fail";
  return "check-pass";
}

export function classifyToolResultEffect(event: unknown): Effect.Effect<ToolEvidenceKind, VerifiedDoneError> {
  return Effect.gen(function* () {
    const rec = decodeToolCallEvent(event);
    if (Result.isFailure(rec)) {
      return yield* Effect.fail(new VerifiedDoneError({ code: "invalid_event", message: "tool event must be an object" }));
    }
    const obj = rec.success;
    const rawTool = asString(obj.toolName) ?? asString(obj.tool) ?? "";
    const tool = rawTool.trim().toLowerCase();
    if (MUTATION_TOOLS.has(tool)) return "mutation";
    if (READ_TOOLS.has(tool)) return "read";
    if (!SHELL_TOOLS.has(tool)) return "unknown";

    const command = eventCommand(obj);
    if (!command) return "unknown";
    if (bashWritesFiles(command)) return "mutation";

    const summary = parseCheckOutput(eventOutputTail(obj)).outcome;
    if (CHECK_COMMAND.test(command)) return resolveCheckOutcome(obj, summary);
    if (READ_ONLY_COMMAND.test(command)) return "read";
    if (summary !== undefined) return resolveCheckOutcome(obj, summary);
    return "unknown";
  });
}

/** Categorize a tool call event into read, mutation, check-pass, check-fail, or unknown. */
export function classifyToolResult(event: ToolCallEvent): ToolEvidenceKind {
  const outcome = Effect.runSync(Effect.result(classifyToolResultEffect(event)));
  return Result.isSuccess(outcome) ? outcome.success : "unknown";
}

/** Compute deterministic RunEvidence over an ordered sequence of tool events. */
export function buildRunEvidence(toolEvents: readonly ToolCallEvent[]): RunEvidence {
  let reads = 0;
  let mutations = 0;
  let checks_passed = 0;
  let checks_failed = 0;
  let unverified_mutations_after_last_check = 0;
  let lastCheckKind: "check-pass" | "check-fail" | null = null;
  const check_summaries: CheckSummaryEntry[] = [];

  for (const event of toolEvents) {
    const kind = classifyToolResult(event);
    if (kind === "read") {
      reads += 1;
    } else if (kind === "mutation") {
      mutations += 1;
      unverified_mutations_after_last_check += 1;
    } else if (kind === "check-pass" || kind === "check-fail") {
      lastCheckKind = kind;
      if (kind === "check-pass") {
        checks_passed += 1;
        unverified_mutations_after_last_check = 0;
      } else {
        checks_failed += 1;
      }
      const parsed = parseCheckOutput(eventOutputTail(event));
      check_summaries.push({
        command: eventCommand(event).trim() || "check",
        kind,
        summary: parsed.line,
      });
    }
  }

  const verified_done = checks_passed > 0 && unverified_mutations_after_last_check === 0 && lastCheckKind === "check-pass";
  const core = {
    verified_done,
    reads,
    mutations,
    checks_passed,
    checks_failed,
    unverified_mutations_after_last_check,
    check_summaries,
    judge_mode: "annotate_only" as const,
  };
  const evidence_sha256 = createHash("sha256").update(JSON.stringify(core)).digest("hex");
  return { ...core, evidence_sha256 };
}

export class VerifiedDoneService extends Context.Service<
  VerifiedDoneService,
  {
    readonly classifyToolResult: (event: ToolCallEvent) => Effect.Effect<ToolEvidenceKind>;
    readonly checkSummary: (outputTail: string) => Effect.Effect<"pass" | "fail" | undefined>;
    readonly buildRunEvidence: (toolEvents: readonly ToolCallEvent[]) => Effect.Effect<RunEvidence>;
  }
>()("vulpine/vulpine-report/VerifiedDoneService") {}

export const verifiedDoneLive: Layer.Layer<VerifiedDoneService> = Layer.succeed(VerifiedDoneService, {
  classifyToolResult: (event) => classifyToolResultEffect(event).pipe(Effect.catch(() => Effect.succeed("unknown" as const))),
  checkSummary: (outputTail) => Effect.sync(() => checkSummary(outputTail)),
  buildRunEvidence: (toolEvents) => Effect.sync(() => buildRunEvidence(toolEvents)),
});

export function buildRunEvidenceEffect(
  toolEvents: readonly ToolCallEvent[],
): Effect.Effect<RunEvidence, never, VerifiedDoneService> {
  return Effect.gen(function* () {
    const svc = yield* VerifiedDoneService;
    return yield* svc.buildRunEvidence(toolEvents);
  });
}
