// One line of advice in the Stop hook when the agent's context first passes 55, 70 or 85 percent of its window since the
// last compaction. VULPINE_CONTEXT_ADVISORY=0 turns it off; VULPINE_CONTEXT_WINDOW_TOKENS sets the window.
//
// Ported from opinionate's methodology/hooks/context-monitor.sh and extended (MIT, Copyright (c) 2025 Mike Kelly, see
// LICENSE-opinionate).

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };

/** The bands, ascending: the advisory fires once per band per compaction. */
export const CONTEXT_BANDS = [55, 70, 85] as const;
export const DEFAULT_WINDOW_TOKENS = 200_000;
export const LARGE_WINDOW_TOKENS = 1_000_000;
/** The harness's hook-output cap, in characters. */
export const HOOK_OUTPUT_CAP_CHARS = 10_000;
export const ADVISORY_SWITCH = "VULPINE_CONTEXT_ADVISORY";
export const WINDOW_SWITCH = "VULPINE_CONTEXT_WINDOW_TOKENS";
const MARK = /\[vulpine-report context band (\d+)%\]/g;
const OFF = new Set(["0", "off", "false", "no"]);

export const ContextBandKindSchema = Schema.Literals(["claude", "codex"]);

export const OccupancySchema = Schema.Struct({
  tokens: Schema.Finite,
  window: Schema.Finite,
  percent: Schema.Finite,
  band: Schema.Int,
});
export type Occupancy = typeof OccupancySchema.Type;

export const AdvisorySchema = Schema.Struct({
  tokens: Schema.Finite,
  window: Schema.Finite,
  percent: Schema.Finite,
  band: Schema.Int,
  text: Schema.String,
});
export type Advisory = typeof AdvisorySchema.Type;

export class ContextBandError extends Data.TaggedError("ContextBandError")<{
  readonly code: "invalid_transcript" | "invalid_kind";
  readonly message: string;
}> {}

const decodeBandKind = Schema.decodeUnknownResult(ContextBandKindSchema);
const PlainRowSchema = Schema.Record(Schema.String, Schema.Unknown);
const PlainRowFromJsonSchema = Schema.fromJsonString(PlainRowSchema);
const PositiveFiniteSchema = Schema.Finite.check(Schema.makeFilter((n) => n > 0));
const PositiveSafeIntSchema = Schema.Int.check(Schema.makeFilter((n) => Number.isSafeInteger(n) && n > 0));
const decodePlainRow = Schema.decodeUnknownResult(PlainRowSchema);
const decodePlainRowFromJson = Schema.decodeUnknownResult(PlainRowFromJsonSchema);
const decodePositiveFinite = Schema.decodeUnknownResult(PositiveFiniteSchema);
const decodePositiveSafeInt = Schema.decodeUnknownResult(PositiveSafeIntSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);

type Usage = { input_tokens?: JsonValue; cache_creation_input_tokens?: JsonValue; cache_read_input_tokens?: JsonValue; [field: string]: JsonValue } | null | undefined;
type Row = typeof PlainRowSchema.Type;

/** The JSON rows of a JSONL text; a line cut at a slice edge is skipped. */
export function jsonlRows(text: string): Row[] {
  const decoded = decodeString(text);
  if (Result.isFailure(decoded)) return [];
  const out: Row[] = [];
  for (const line of decoded.success.split("\n")) {
    const row = parseRow(line);
    if (row) out.push(row);
  }
  return out;
}

function parseRow(line: string): Row | null {
  if (!line.trim()) return null;
  const decoded = decodePlainRowFromJson(line);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

const count = (value: unknown): number => {
  const decoded = decodePositiveFinite(value);
  return Result.isSuccess(decoded) ? decoded.success : 0;
};

/** The context one assistant message was given: input + cache-creation + cache-read tokens. */
export function usageTokens(usage: Usage): number {
  const rec = decodePlainRow(usage);
  if (Result.isFailure(rec)) return 0;
  return count(rec.success.input_tokens) + count(rec.success.cache_creation_input_tokens) + count(rec.success.cache_read_input_tokens);
}

/** The window the percent is taken of. */
export function windowFor(peakTokens: number, env: NodeJS.ProcessEnv): number {
  const decoded = decodePositiveSafeInt(Number(env[WINDOW_SWITCH]));
  if (Result.isSuccess(decoded)) return decoded.success;
  return peakTokens > DEFAULT_WINDOW_TOKENS ? LARGE_WINDOW_TOKENS : DEFAULT_WINDOW_TOKENS;
}

/** The highest band at or under the percent; 0 below the first. */
export function bandOf(percent: number): number {
  let band = 0;
  for (const threshold of CONTEXT_BANDS) if (percent >= threshold) band = threshold;
  return band;
}

export function advisoryEnabled(env: NodeJS.ProcessEnv): boolean {
  return !OFF.has(String(env[ADVISORY_SWITCH] ?? "").trim().toLowerCase());
}

/** How one harness's transcript says occupancy, turn-endings and compaction. */
type Shape = {
  /** A substring every occupancy line has (a cheap pre-filter). */
  hint: string;
  /** A substring and row test for the compaction boundary. */
  boundaryHint: string;
  boundary: (row: Row) => boolean;
  /** The context one call was given, or null for a row that is not an occupancy reading. */
  tokens: (row: Row) => number | null;
  /** The window the row itself names (codex's model_context_window), or null. */
  window: (row: Row) => number | null;
  /** A genuine prompt: the turn before it ended. */
  prompt: (row: Row) => boolean;
};

const asRow = (v: unknown): Row | null => {
  const decoded = decodePlainRow(v);
  return Result.isSuccess(decoded) ? decoded.success : null;
};

const CLAUDE: Shape = {
  hint: '"usage"',
  boundaryHint: "compact_boundary",
  boundary: (row) => row.type === "system" && row.subtype === "compact_boundary",
  tokens: (row) => {
    const msg = asRow(row.message);
    const usage = msg ? asRow(msg.usage) : null;
    return row.type === "assistant" && row.isSidechain !== true && usage
      ? count(usage.input_tokens) + count(usage.cache_creation_input_tokens) + count(usage.cache_read_input_tokens)
      : null;
  },
  window: () => null,
  prompt: (row) => {
    if (row.type !== "user" || row.isMeta === true || row.isCompactSummary === true || row.isSidechain === true) return false;
    const content = asRow(row.message)?.content;
    if (Result.isSuccess(decodeString(content))) return true;
    return Array.isArray(content) && !content.some((block) => asRow(block)?.type === "tool_result");
  },
};

const codexInfo = (row: Row): Row | null => {
  const payload = asRow(row.payload);
  return row.type === "event_msg" && payload?.type === "token_count" ? asRow(payload.info) : null;
};

const CODEX: Shape = {
  hint: '"token_count"',
  boundaryHint: '"compacted"',
  boundary: (row) => row.type === "compacted",
  tokens: (row) => {
    const last = asRow(codexInfo(row)?.last_token_usage);
    if (!last) return null;
    return count(last.total_tokens) || count(last.input_tokens) + count(last.output_tokens);
  },
  window: (row) => {
    const given = decodePositiveSafeInt(codexInfo(row)?.model_context_window);
    return Result.isSuccess(given) ? given.success : null;
  },
  prompt: (row) => row.type === "event_msg" && asRow(row.payload)?.type === "user_message",
};

/** The lines after the last compaction boundary (all of them when there is none). */
function sinceCompaction(text: string, shape: Shape): string[] {
  const lines = text.split("\n");
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    const line = lines[i]!;
    if (line.includes(shape.boundaryHint)) {
      const row = parseRow(line);
      if (row && shape.boundary(row)) return lines.slice(i + 1);
    }
  }
  return lines;
}

/** The band reached at earlier turn-endings, or named by an earlier advisory. */
function priorBand(lines: string[], window: number, shape: Shape): number {
  let prior = 0;
  let pending: number | null = null;
  for (const line of lines) {
    for (const mark of line.matchAll(MARK)) {
      const value = Number(mark[1]);
      if (Number.isFinite(value)) prior = Math.max(prior, value);
    }
    const row = parseRow(line);
    if (!row) continue;
    const tokens = shape.tokens(row);
    if (tokens !== null) pending = tokens;
    else if (shape.prompt(row) && pending !== null) {
      prior = Math.max(prior, bandOf((pending / window) * 100));
      pending = null;
    }
  }
  return prior;
}

/** The one advisory line (at most a few hundred characters). */
export function advisoryText(o: Occupancy): string {
  const thousands = (n: number) => Math.round(n).toLocaleString("en-US");
  return (
    `[vulpine-report context band ${o.band}%] Context is about ${Math.round(o.percent)}% full ` +
    `(${thousands(o.tokens)} of ${thousands(o.window)} tokens at the latest turn). ` +
    "Write the handoff now: commit what is done, note the next step and what is left, then go on. " +
    `This is advice, not a block; it comes once per band (${CONTEXT_BANDS.join(" / ")} %) until the next compaction. ` +
    `Switch: ${ADVISORY_SWITCH}=0.`
  );
}

/** The Stop hook's non-blocking output for the advisory. */
export function advisoryOutput(text: string): string {
  return JSON.stringify({ hookSpecificOutput: { hookEventName: "Stop", additionalContext: text } });
}

/** The window a codex stage's percent is taken of: its rollout's own, else the env's; null = none known. */
function codexWindow(named: number | null, env: NodeJS.ProcessEnv): number | null {
  if (named !== null) return named;
  const given = decodePositiveSafeInt(Number(env[WINDOW_SWITCH]));
  return Result.isSuccess(given) ? given.success : null;
}

function computeAdvisory(transcript: string, env: NodeJS.ProcessEnv, kind: "claude" | "codex"): Advisory | null {
  if (!advisoryEnabled(env)) return null;
  const shape = kind === "codex" ? CODEX : CLAUDE;
  const lines = sinceCompaction(transcript, shape);
  let latest: number | null = null;
  let named: number | null = null;
  let peak = 0;
  for (const line of lines) {
    if (!line.includes(shape.hint)) continue;
    const row = parseRow(line);
    const tokens = row ? shape.tokens(row) : null;
    if (row && tokens !== null) {
      latest = tokens;
      named = shape.window(row) ?? named;
      peak = Math.max(peak, latest);
    }
  }
  if (latest === null) return null;
  const window = kind === "codex" ? codexWindow(named, env) : windowFor(peak, env);
  if (window === null) return null;
  const percent = (latest / window) * 100;
  const band = bandOf(percent);
  if (band === 0 || band <= priorBand(lines, window, shape)) return null;
  const occupancy = { tokens: latest, window, percent, band };
  return { ...occupancy, text: advisoryText(occupancy) };
}

export function evaluateContextAdvisoryEffect(
  transcript: string,
  env: NodeJS.ProcessEnv,
  kind: "claude" | "codex" = "claude",
): Effect.Effect<Advisory | null, ContextBandError> {
  return Effect.gen(function* () {
    const decodedTranscript = decodeString(transcript);
    if (Result.isFailure(decodedTranscript)) {
      return yield* Effect.fail(new ContextBandError({ code: "invalid_transcript", message: "transcript must be a string" }));
    }
    const parsedKind = decodeBandKind(kind);
    if (Result.isFailure(parsedKind)) {
      return yield* Effect.fail(new ContextBandError({ code: "invalid_kind", message: `unsupported context-band kind: ${String(kind)}` }));
    }
    return yield* Effect.sync(() => computeAdvisory(decodedTranscript.success, env, parsedKind.success));
  });
}

export class ContextBandService extends Context.Service<
  ContextBandService,
  {
    readonly evaluate: (
      transcript: string,
      env: NodeJS.ProcessEnv,
      kind?: "claude" | "codex",
    ) => Effect.Effect<Advisory | null, ContextBandError>;
    readonly formatOutput: (advisory: Advisory) => Effect.Effect<string>;
  }
>()("vulpine/vulpine-report/ContextBandService") {}

export const contextBandLive: Layer.Layer<ContextBandService> = Layer.succeed(ContextBandService, {
  evaluate: evaluateContextAdvisoryEffect,
  formatOutput: (advisory) => Effect.sync(() => advisoryOutput(advisory.text)),
});

/** The advisory this transcript earns at this Stop, or null (a claude transcript unless `kind` says codex). */
export function contextAdvisory(transcript: string, env: NodeJS.ProcessEnv, kind: "claude" | "codex" = "claude"): Advisory | null {
  const outcome = Effect.runSync(
    Effect.result(
      Effect.gen(function* () {
        const svc = yield* ContextBandService;
        return yield* svc.evaluate(transcript, env, kind);
      }).pipe(Effect.provide(contextBandLive)),
    ),
  );
  return Result.isSuccess(outcome) ? outcome.success : null;
}
