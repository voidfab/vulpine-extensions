// report: the pi extension. In a herdr pane it registers `submit_task_report` and writes each report as a private JSON
// file named after the pane.
//
// The run-evidence classifier (CHECK_COMMAND, checkSummary, classifyToolResult and the evidence record) is ported from
// pi-warden's src/done.ts (MIT, see LICENSE-pi-warden).

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { Type } from "typebox";
import { execFile } from "node:child_process";
import { randomBytes } from "node:crypto";
import { constants as fsConstants, existsSync, promises as fs, readFileSync, statSync } from "node:fs";
import path from "node:path";
import os from "node:os";

export class ReportValidationError extends Data.TaggedError("ReportValidationError")<{
  readonly code: "invalid_params" | "invalid_finding";
  readonly message: string;
}> {}

export class ReportStorageError extends Data.TaggedError("ReportStorageError")<{
  readonly code: "invalid_name" | "write_failed" | "room_failed";
  readonly message: string;
}> {}

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

function ownProp(obj: object, key: string): unknown {
  return Object.hasOwn(obj, key) ? Reflect.get(obj, key) : undefined;
}

export async function appendFileNoFollow(file: string, content: string): Promise<void> {
  const handle = await fs.open(file, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_APPEND | fsConstants.O_NOFOLLOW, 0o600);
  try {
    const stat = await handle.stat();
    if (!stat.isFile()) throw new Error("refusing to append to non-regular file");
    await handle.writeFile(content, "utf8");
  } finally {
    await handle.close();
  }
}

export async function readRegularTextBounded(file: string, maxBytes: number): Promise<string | null> {
  if (!file || file.includes("\0")) return null;
  let handle: fs.FileHandle | null = null;
  try {
    handle = await fs.open(file, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK);
    const stat = await handle.stat();
    if (!stat.isFile() || stat.size > maxBytes) return null;
    const buffer = Buffer.allocUnsafe(maxBytes + 1);
    let total = 0;
    while (total < buffer.length) {
      const { bytesRead } = await handle.read(buffer, total, buffer.length - total, null);
      if (bytesRead === 0) break;
      total += bytesRead;
    }
    if (total > maxBytes) return null;
    return buffer.subarray(0, total).toString("utf8");
  } catch {
    return null;
  } finally {
    await handle?.close().catch(() => {
    });
  }
}


export const REPORT_STATUSES = ["done", "blocked", "incomplete"] as const;
export type ReportStatus = (typeof REPORT_STATUSES)[number];
export const ReportStatusSchema = Schema.Literals(REPORT_STATUSES);

/** Evidence kinds, the pi-subagents acceptance vocabulary. */
export const EVIDENCE_KINDS = [
  "changed-files",
  "tests-added",
  "tests-run",
  "commands-run",
  "validation-output",
  "diff-summary",
  "review-findings",
  "review-finding",
  "residual-risks",
  "no-staged-files",
  "manual-notes",
  "review-verdict",
] as const;
export type EvidenceKind = (typeof EVIDENCE_KINDS)[number];
export const EvidenceKindSchema = Schema.Literals(EVIDENCE_KINDS);

/** The closed words a review's verdict takes. */
export const REVIEW_VERDICTS = ["ACCEPT", "REVISE"] as const;
export type ReviewVerdict = (typeof REVIEW_VERDICTS)[number];
export const ReviewVerdictSchema = Schema.Literals(REVIEW_VERDICTS);

/** A review-verdict text as its closed word, or null when it is not one. */
export function reviewVerdictWord(text: unknown): ReviewVerdict | null {
  const decoded = decodeString(text);
  if (Result.isFailure(decoded)) return null;
  const word = decoded.success.replace(/^\s*verdict\s*:?\s*/i, "").trim().toUpperCase();
  const verdict = decodeReviewVerdict(word);
  return Result.isSuccess(verdict) ? verdict.success : null;
}

export const SUMMARY_MAX_CHARS = 400;
export const EVIDENCE_TEXT_MAX_CHARS = 600;
export const REVIEW_FINDING_TITLE_MAX_CHARS = 140;
export const REVIEW_FINDING_BODY_MAX_CHARS = 2000;
export const REVIEW_FINDING_TEXT_MAX_CHARS = 2600;
export const REVIEW_FINDING_PRIORITIES = ["P0", "P1", "P2", "P3"] as const;
export type ReviewFindingPriority = (typeof REVIEW_FINDING_PRIORITIES)[number];
export const ReviewFindingPrioritySchema = Schema.Literals(REVIEW_FINDING_PRIORITIES);
export const REVIEW_FINDING_CATEGORIES = ["bug", "security", "regression", "test_gap", "maintainability"] as const;
export type ReviewFindingCategory = (typeof REVIEW_FINDING_CATEGORIES)[number];
export const ReviewFindingCategorySchema = Schema.Literals(REVIEW_FINDING_CATEGORIES);
export type ReviewFinding = {
  title: string;
  body: string;
  priority: ReviewFindingPriority;
  confidence: number;
  category: ReviewFindingCategory;
  code_location: { file_path: string; line: number };
};
export const MAX_EVIDENCE_ITEMS = 12;
export const MAX_NEXT_STEPS = 8;
export const MAX_REFERENCES = 20;
export const HERDR_PANE_ID_RE = /^w[0-9A-Za-z]{1,12}:p[0-9A-Za-z]{1,24}$/;


export type ToolOutcome = "read" | "mutation" | "check-pass" | "check-fail" | "unknown";

/** Commands whose success is evidence that the work was verified. */
export const CHECK_COMMAND =
  /\b(?:(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|check|lint|typecheck|build|verify|ci)\b|(?:npx|pnpm|bunx)\s+(?:tsc|jest|vitest|mocha|eslint|biome|prettier\s+--check)\b|pytest|jest|vitest|mocha|tsc|eslint|biome\s+check|ruff|mypy|flake8|pylint|black\s+--check|cargo\s+(?:test|check|build|clippy)|go\s+(?:test|vet|build)|make\s+(?:test|check|lint|build)|mvn\s+(?:test|verify)|gradle\w*\s+(?:test|check|build)|dotnet\s+(?:test|build)|node\s+--test|deno\s+(?:test|check|lint)|rspec|rake\s+test|mix\s+test|phpunit|swift\s+(?:test|build)|xcodebuild\s+test|ctest|zig\s+(?:test|build)|just\s+(?:test|check|lint|qa-selftest))\b/;

const READ_ONLY_COMMAND = /^\s*(?:cat|head|tail|less|ls|find|grep|rg|ugrep|git\s+(?:status|log|diff|show|branch)|wc|stat|file|which|echo|pwd|env|printenv|sed\s+-n|jq|du|df)\b/;

/**
 * Recognise a test / type-check runner's own summary in tool output: node:test,
 * jest/vitest, pytest, cargo, go test, tsc. The outcome it reports, or undefined.
 */
export function checkSummary(output: string): "pass" | "fail" | undefined {
  const tail = output.slice(-6000);
  const nodeTest = /\u2139 (?:tests|pass|fail) \d+/.test(tail) && /\u2139 fail (\d+)/.exec(tail);
  if (nodeTest) return Number(nodeTest[1]) > 0 ? "fail" : "pass";
  const jest = /^Tests:\s+(?:(\d+) failed, )?.*?\d+ total/m.exec(tail);
  if (jest) return jest[1] && Number(jest[1]) > 0 ? "fail" : "pass";
  const pytest = /^=+ .*?(?:(\d+) failed|(\d+) error).*?in [\d.]+s/m.exec(tail) ?? /^=+ (\d+) passed.*? in [\d.]+s =+$/m.exec(tail);
  if (pytest) return /\d+ (?:failed|error)/.test(pytest[0]) ? "fail" : "pass";
  const cargoOrGo = /^test result: (ok|FAILED)\./m.exec(tail) ?? /^(ok|FAIL)\s+\S+\s+[\d.]+s$/m.exec(tail);
  if (cargoOrGo) return cargoOrGo[1] === "ok" ? "pass" : "fail";
  const bunTest = /^\s*(\d+) pass\s*$/m.test(tail) && /^\s*(\d+) fail\s*$/m.exec(tail);
  if (bunTest) return Number(bunTest[1]) > 0 ? "fail" : "pass";
  if (/\berror TS\d{4}:/.test(tail)) return "fail";
  return undefined;
}

const SCRATCH_TARGET = /^(?:\/dev\/|\/tmp\/|\/private\/tmp\/|\/var\/folders\/|\$\{?TMPDIR\}?)/;
const WRITING_PROGRAM = /^(?:touch|mkdir|rm|rmdir|mv|cp|ln|install|truncate|patch|tee)$/;
const COMMAND_PREFIX = /^(?:sudo|command|exec|xargs|time|nice|nohup|env)$|^[A-Za-z_][A-Za-z0-9_]*=/;

function writesToWork(target: string): boolean {
  if (target === "") return false;
  if (target.split("/").includes("..")) return true;
  return !SCRATCH_TARGET.test(target);
}

/** Does this bash command write a file outside /dev and temp dirs? */
export function bashWritesFiles(command: string): boolean {
  const bare = command
    .replace(/<<-?\s*(['"]?)(\w+)\1([^\n]*)\n[\s\S]*?(?:\n\s*\2\s*(?=\n|$)|$)/g, "<<$2$3")
    .replace(/'[^']*'/g, "''")
    .replace(/"(?:[^"\\]|\\.)*"/g, '""');
  for (const redirect of bare.matchAll(/(?:^|[^<>&\d])\d*(?:&>>?|>>?\|?)(?!&)\s*([^\s;&|<>()]*)/g)) {
    if (writesToWork(redirect[1])) return true;
  }
  for (const segment of bare.split(/&&|\|\||[;|\n(`]|\$\(/)) {
    const words = segment.trim().split(/\s+/).filter(Boolean);
    let fromXargs = false;
    while (words.length && COMMAND_PREFIX.test(words[0])) {
      const prefix = words.shift();
      fromXargs ||= prefix === "xargs";
    }
    const program = (words[0] ?? "").replace(/^.*\//, "");
    const args = words.slice(1).filter((word) => !word.startsWith("-"));
    if (WRITING_PROGRAM.test(program) && (program === "patch" || fromXargs || args.some(writesToWork))) return true;
    if ((program === "sed" || program === "perl") && words.slice(1).some((word) => /^-[a-zA-Z]*i/.test(word))) return true;
    if (program === "git" && (words[1] === "apply" || words[1] === "am")) return true;
  }
  return false;
}

/** What a finished tool call contributes. write / edit, and bash commands that write files, count as code changes. */
export function classifyToolResult(tool: string, input: JsonRecord, failed: boolean, output?: string): ToolOutcome {
  if (tool === "write" || tool === "edit") return "mutation";
  if (tool === "read" || tool === "grep" || tool === "find" || tool === "ls") return "read";
  if (tool !== "bash") return "unknown";
  const command = typeof input.command === "string" ? input.command : "";
  if (!command) return "unknown";
  if (bashWritesFiles(command)) return "mutation";
  if (CHECK_COMMAND.test(command)) return failed ? "check-fail" : "check-pass";
  const summary = output === undefined ? undefined : checkSummary(output);
  if (summary) return summary === "fail" || failed ? "check-fail" : "check-pass";
  return READ_ONLY_COMMAND.test(command) ? "read" : "unknown";
}


export type CheckVerdict = "pass" | "fail" | "empty" | "environmental";
export type TestCounts = { runner: "cargo" | "pytest" | "bun" | "jest"; passed: number; failed: number; filtered: number | null; skipped: number };

/** pi's bash tool throws with "Command exited with code N" as the last line
 * on a non-zero exit; a result that is not an error exited 0; a timeout or an
 * abort has no exit code. */
export function exitCodeFrom(output: string, isError: boolean): number | null {
  if (!isError) return 0;
  const m = /Command exited with code (\d+)\s*$/.exec(output);
  return m ? Number(m[1]) : null;
}

/** The test runner's own counts, from its summary lines; null when the output
 * states none. cargo prints one `test result:` line per test binary — summed. */
export function testCounts(output: string): TestCounts | null {
  const tail = output.slice(-20000);
  const cargo = [...tail.matchAll(/^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; (\d+) filtered out/gm)];
  if (cargo.length) {
    const sum = (i: number) => cargo.reduce((n, m) => n + Number(m[i]), 0);
    return { runner: "cargo", passed: sum(1), failed: sum(2), filtered: sum(4), skipped: sum(3) };
  }
  const pytestLines = [
    ...tail.matchAll(/^=*\s*((?:\d+ (?:passed|failed|errors?|skipped|deselected|xfailed|xpassed|warnings?)(?:, )?)+) in [\d.]+s\b.*$|^=*\s*no tests ran in [\d.]+s\b.*$/gm),
  ];
  if (pytestLines.length) {
    const line = pytestLines[pytestLines.length - 1][0];
    const count = (re: RegExp) => [...line.matchAll(re)].reduce((n, m) => n + Number(m[1]), 0);
    return {
      runner: "pytest",
      passed: count(/(\d+) (?:passed|xpassed)/g),
      failed: count(/(\d+) (?:failed|errors?)\b/g),
      filtered: count(/(\d+) deselected/g),
      skipped: count(/(\d+) (?:skipped|xfailed)/g),
    };
  }
  const bunPass = /^\s*(\d+) pass\s*$/m.exec(tail);
  const bunFail = /^\s*(\d+) fail\s*$/m.exec(tail);
  if (bunPass && bunFail) {
    const skip = /^\s*(\d+) skip\s*$/m.exec(tail);
    return { runner: "bun", passed: Number(bunPass[1]), failed: Number(bunFail[1]), filtered: null, skipped: skip ? Number(skip[1]) : 0 };
  }
  const jest = /^Tests:\s+(.*?\d+ total)/m.exec(tail);
  if (jest) {
    const field = (word: string) => Number(new RegExp(`(\\d+) ${word}`).exec(jest[1])?.[1] ?? 0);
    return { runner: "jest", passed: field("passed"), failed: field("failed"), filtered: null, skipped: field("skipped") + field("todo") };
  }
  return null;
}

/** A check's verdict from what its run proves. */
export function checkVerdict(outcome: "check-pass" | "check-fail", exitCode: number | null, counts: TestCounts | null): CheckVerdict {
  if (exitCode === 127) return "environmental";
  if (counts && counts.passed + counts.failed === 0) return "empty";
  if (counts && counts.failed > 0) return "fail";
  return outcome === "check-pass" ? "pass" : "fail";
}

export type CheckRecord = {
  call: string;
  passed: boolean;
  /** The exact shell command pi's bash tool ran, secrets masked, bounded. */
  command?: string;
  exit_code?: number | null;
  verdict?: CheckVerdict;
  counts?: TestCounts | null;
  output_truncated?: boolean;
};

export type RunEvidence = {
  mutations: number;
  checks: CheckRecord[];
  /** How many checks had run when the latest mutation landed. */
  checks_before_mutation: number;
};

export function emptyEvidence(): RunEvidence {
  return { mutations: 0, checks: [], checks_before_mutation: 0 };
}

const SECRET_RE =
  /((?:--?(?:token|secret|password|passwd|api[_-]?key)\b|\b[A-Z0-9_]*(?:token|secret|password|passwd|api[_-]?key)\b|\bauthorization\b)\s*[=:\s]\s*(?:bearer\s+)?['"]?)([^\s'"]+)/gi;
const RAW_SECRET_RE =
  /\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|sk-(?:proj-|ant-api\d+-)?[A-Za-z0-9_-]{20,})\b/g;
const MAX_CHECK_CALL_CHARS = 200;
const MAX_CHECK_COMMAND_CHARS = 2000;
export const MAX_EVIDENCE_CHECKS = 12;

/** A check's command as it may be logged: bounded, one line, secrets masked. */
export function redactCall(command: string): string {
  const line = oneLine(command).replace(SECRET_RE, "$1***").replace(RAW_SECRET_RE, "***");
  return line.length > MAX_CHECK_CALL_CHARS ? `${line.slice(0, MAX_CHECK_CALL_CHARS)}…` : line;
}

/** The exact command as it may be recorded: secrets masked, newlines kept, bounded. */
export function redactCommand(command: string): string {
  const masked = command.replace(SECRET_RE, "$1***").replace(RAW_SECRET_RE, "***");
  return masked.length > MAX_CHECK_COMMAND_CHARS ? `${masked.slice(0, MAX_CHECK_COMMAND_CHARS)}…` : masked;
}

export function recordOutcome(
  evidence: RunEvidence,
  outcome: ToolOutcome,
  input: JsonRecord,
  result?: { output?: string; isError?: boolean },
): void {
  if (outcome === "mutation") {
    evidence.mutations += 1;
    evidence.checks_before_mutation = evidence.checks.length;
  }
  if (outcome === "check-pass" || outcome === "check-fail") {
    const command = typeof input.command === "string" ? input.command : "check";
    const output = result?.output ?? "";
    const exitCode = result ? exitCodeFrom(output, result.isError === true) : outcome === "check-pass" ? 0 : null;
    const counts = testCounts(output);
    const verdict = checkVerdict(outcome, exitCode, counts);
    evidence.checks.push({
      call: redactCall(command),
      passed: verdict === "pass",
      command: redactCommand(command),
      exit_code: exitCode,
      verdict,
      counts,
      ...(/\[Showing (?:lines|last) /.test(output) ? { output_truncated: true } : {}),
    });
  }
}

function verdictOf(check: CheckRecord): CheckVerdict {
  return check.verdict ?? (check.passed ? "pass" : "fail");
}

/** The checks that ran after the latest change — the only ones that speak for the code as it stands. */
export function freshChecks(evidence: RunEvidence): RunEvidence["checks"] {
  return evidence.checks.slice(evidence.checks_before_mutation);
}

export type Verified = "verified" | "unverified" | "check_failed" | "no_mutations";

/** verified: a fresh check passed after the last edit; unverified: edits with no fresh check;
 * check_failed: the fresh checks ran and none passed; no_mutations: nothing was edited. */
export function verifiedVerdict(evidence: RunEvidence): Verified {
  if (evidence.mutations === 0) return "no_mutations";
  const fresh = freshChecks(evidence).map(verdictOf);
  if (fresh.includes("pass")) return "verified";
  return fresh.includes("fail") ? "check_failed" : "unverified";
}

export type RunEvidenceRecord = {
  mutations: number;
  checks_passed: number;
  checks_failed: number;
  checks_before_mutation: number;
  fresh_checks_passed: number;
  fresh_checks_failed: number;
  /** Checks that ran zero tests / could not run (exit 127): counted in neither passed nor failed. */
  checks_empty: number;
  checks_environmental: number;
  verified: Verified;
  /** The last few checks, newest last; `fresh` = ran after the last edit. */
  checks: (CheckRecord & { fresh: boolean })[];
};

export function evidenceRecord(evidence: RunEvidence): RunEvidenceRecord {
  const fresh = freshChecks(evidence);
  const count = (list: CheckRecord[], verdict: CheckVerdict) => list.filter((c) => verdictOf(c) === verdict).length;
  const first = Math.max(0, evidence.checks.length - MAX_EVIDENCE_CHECKS);
  return {
    mutations: evidence.mutations,
    checks_passed: count(evidence.checks, "pass"),
    checks_failed: count(evidence.checks, "fail"),
    checks_before_mutation: evidence.checks_before_mutation,
    fresh_checks_passed: count(fresh, "pass"),
    fresh_checks_failed: count(fresh, "fail"),
    checks_empty: count(evidence.checks, "empty"),
    checks_environmental: count(evidence.checks, "environmental"),
    verified: verifiedVerdict(evidence),
    checks: evidence.checks.slice(first).map((check, i) => ({ ...check, fresh: first + i >= evidence.checks_before_mutation })),
  };
}

/** The text of a tool result, for the runner-summary read. */
export function resultText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((part): part is { type: "text"; text: string } => Boolean(part) && typeof part === "object" && Reflect.get(part, "type") === "text" && typeof Reflect.get(part, "text") === "string")
    .map((part) => part.text)
    .join("\n");
}

const SubmitTaskReportParamsSchema = Type.Object(
  {
    status: Type.Union(REPORT_STATUSES.map((s) => Type.Literal(s))),
    summary: Type.String({ minLength: 1, maxLength: SUMMARY_MAX_CHARS }),
    evidence: Type.Optional(
      Type.Array(
        Type.Object(
          {
            kind: Type.Union(EVIDENCE_KINDS.map((k) => Type.Literal(k))),
            text: Type.String({ minLength: 1, maxLength: REVIEW_FINDING_TEXT_MAX_CHARS }),
          },
          { additionalProperties: false },
        ),
        { maxItems: MAX_EVIDENCE_ITEMS },
      ),
    ),
    references: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 300 }), { maxItems: MAX_REFERENCES })),
    next_steps: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 300 }), { maxItems: MAX_NEXT_STEPS })),
    blocked_on: Type.Optional(Type.String({ minLength: 1, maxLength: 300 })),
    verdict: Type.Optional(Type.Union(REVIEW_VERDICTS.map((v) => Type.Literal(v)))),
  },
  { additionalProperties: false },
);

export type TaskReport = {
  schema: "vulpine.agent-report/v1";
  pane_id: string;
  seq: number;
  at: string;
  status: ReportStatus;
  summary: string;
  evidence: { kind: EvidenceKind; text: string }[];
  references: string[];
  next_steps: string[];
  blocked_on: string | null;
  cwd: string;
  agent: "pi";
  session_path: string | null;
  mission_file: string | null;
  /** The herdr.goal/v1 record staged beside the mission, if any. */
  goal: { objective: string; acceptance: string[]; constraints: string[] } | null;
  first_report: boolean;
  /** What the run's tool calls prove, independent of the summary. */
  run_evidence?: RunEvidenceRecord;
  /** What a later verifier needs to re-prove the report. */
  mission?: string;
  head_sha?: string | null;
  base_sha?: string | null;
  dirty?: boolean | null;
  dirty_paths?: number | null;
  agent_kind?: "pi";
  provider?: string | null;
  model?: string | null;
  handoff?: Handoff | null;
  /** The review's structured verdict (the `verdict` parameter or a
   * review-verdict evidence item); absent when the report gave none. */
  review_verdict?: ReviewVerdict;
  /** The fence the mission carried (the goal sidecar's `fence`, else the
   * mission's `Report fence:` line), echoed so a dispatcher can match the
   * report to its own attempt; absent when the mission carried none. */
  fence?: StageFence;
  usage?: ReportUsage;
  prompt?: ReportPrompt;
};

export const USAGE_CLASSES = ["metered", "floor", "plan_covered", "unrated", "estimate"] as const;
export type UsageClass = (typeof USAGE_CLASSES)[number];
export const UsageClassSchema = Schema.Literals(USAGE_CLASSES);
export type ReportUsage = {
  turns: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cost_usd: number;
  class: UsageClass;
};

export type PromptContextFile = { path: string; chars: number };
export type ReportPrompt = {
  context_files: PromptContextFile[];
  tools: string[];
  system_prompt_chars: number;
  forced: boolean;
};

export const StageFenceSchema = Schema.Struct({
  nonce: Schema.String,
  attempt: Schema.Int,
});
export type StageFence = typeof StageFenceSchema.Type;
export const HerdrPaneGateSchema = Schema.Struct({
  HERDR_ENV: Schema.Literal("1"),
  HERDR_PANE_ID: Schema.String.check(Schema.makeFilter((s) => HERDR_PANE_ID_RE.test(s))),
});

const PlainRecordSchema = Schema.Record(Schema.String, Schema.Unknown);
const PlainRecordFromJsonSchema = Schema.fromJsonString(PlainRecordSchema);
const UnknownFromJsonSchema = Schema.fromJsonString(Schema.Unknown);
const PositiveIntSchema = Schema.Int.check(Schema.makeFilter((n) => n >= 1));
const ConfidenceSchema = Schema.Finite.check(Schema.makeFilter((n) => n >= 0 && n <= 1));

const decodeStageFence = Schema.decodeUnknownResult(StageFenceSchema);
const decodeHerdrPaneGate = Schema.decodeUnknownResult(HerdrPaneGateSchema);
const decodeReportStatus = Schema.decodeUnknownResult(ReportStatusSchema);
const decodeEvidenceKind = Schema.decodeUnknownResult(EvidenceKindSchema);
const decodeReviewVerdict = Schema.decodeUnknownResult(ReviewVerdictSchema);
const decodeFindingPriority = Schema.decodeUnknownResult(ReviewFindingPrioritySchema);
const decodeFindingCategory = Schema.decodeUnknownResult(ReviewFindingCategorySchema);
const decodeUsageClass = Schema.decodeUnknownResult(UsageClassSchema);
const decodePlainRecord = Schema.decodeUnknownResult(PlainRecordSchema);
const decodePlainRecordFromJson = Schema.decodeUnknownResult(PlainRecordFromJsonSchema);
const decodeUnknownFromJson = Schema.decodeUnknownResult(UnknownFromJsonSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodePositiveInt = Schema.decodeUnknownResult(PositiveIntSchema);
const decodeConfidence = Schema.decodeUnknownResult(ConfidenceSchema);

export type Handoff = { name: string; branch: string | null; path: string; base_sha: string | null };

/** What a re-prover needs beyond the report itself. */
export type Provenance = {
  mission: string;
  head_sha: string | null;
  base_sha: string | null;
  dirty: boolean | null;
  dirty_paths: number | null;
  provider: string | null;
  model: string | null;
  handoff: Handoff | null;
};

const CONTROL_RE = new RegExp(`[${String.fromCharCode(0x00)}-${String.fromCharCode(0x08)}${String.fromCharCode(0x0b)}${String.fromCharCode(0x0c)}${String.fromCharCode(0x0e)}-${String.fromCharCode(0x1f)}${String.fromCharCode(0x7f)}-${String.fromCharCode(0x9f)}]|\\p{Bidi_Control}`, "u");
const REVIEW_FINDING_KEYS = new Set(["title", "body", "priority", "confidence", "category", "code_location"]);
const REVIEW_LOCATION_KEYS = new Set(["file_path", "line"]);
const REVIEW_LOCATION_PATH_MAX_CHARS = 500;

function failFinding(message: string): Effect.Effect<never, ReportValidationError> {
  return Effect.fail(new ReportValidationError({ code: "invalid_finding", message }));
}

function failParams(message: string): Effect.Effect<never, ReportValidationError> {
  return Effect.fail(new ReportValidationError({ code: "invalid_params", message }));
}

function validateCodeLocationEffect(loc: unknown): Effect.Effect<{ file_path: string; line: number }, ReportValidationError> {
  return Effect.gen(function* () {
    const rec = decodePlainRecord(loc);
    if (Result.isFailure(rec)) return yield* failFinding("review-finding code_location must be an object");
    for (const key of Object.keys(rec.success)) {
      if (!REVIEW_LOCATION_KEYS.has(key)) return yield* failFinding(`unknown code_location property: ${key}`);
    }
    const filePath = decodeString(rec.success.file_path);
    const line = decodePositiveInt(rec.success.line);
    if (
      Result.isFailure(filePath) ||
      filePath.success.trim().length === 0 ||
      filePath.success.length > REVIEW_LOCATION_PATH_MAX_CHARS ||
      CONTROL_RE.test(filePath.success) ||
      /[\r\n]/.test(filePath.success)
    ) {
      return yield* failFinding("review-finding code_location.file_path must be a non-empty string");
    }
    if (Result.isFailure(line)) {
      return yield* failFinding("review-finding code_location.line must be an integer >= 1");
    }
    return { file_path: filePath.success, line: line.success };
  });
}

export function validateReviewFindingEffect(raw: unknown): Effect.Effect<ReviewFinding, ReportValidationError> {
  return Effect.gen(function* () {
    const rec = decodePlainRecord(raw);
    if (Result.isFailure(rec)) return yield* failFinding("review-finding must be an object");
    for (const key of Object.keys(rec.success)) {
      if (!REVIEW_FINDING_KEYS.has(key)) return yield* failFinding(`unknown review-finding property: ${key}`);
    }
    const title = decodeString(rec.success.title);
    if (Result.isFailure(title) || title.success.trim().length === 0) {
      return yield* failFinding("review-finding title must be a non-empty string");
    }
    if (title.success.length > REVIEW_FINDING_TITLE_MAX_CHARS || CONTROL_RE.test(title.success)) {
      return yield* failFinding(`review-finding title must be at most ${REVIEW_FINDING_TITLE_MAX_CHARS} plain-text chars`);
    }
    const body = decodeString(rec.success.body);
    if (Result.isFailure(body) || body.success.length > REVIEW_FINDING_BODY_MAX_CHARS || CONTROL_RE.test(body.success)) {
      return yield* failFinding(`review-finding body must be at most ${REVIEW_FINDING_BODY_MAX_CHARS} plain-text chars`);
    }
    const priority = decodeFindingPriority(rec.success.priority);
    if (Result.isFailure(priority)) return yield* failFinding("review-finding priority must be P0, P1, P2, or P3");
    const confidence = decodeConfidence(rec.success.confidence);
    if (Result.isFailure(confidence)) {
      return yield* failFinding("review-finding confidence must be a finite number in [0, 1]");
    }
    const category = decodeFindingCategory(rec.success.category);
    if (Result.isFailure(category)) {
      return yield* failFinding("review-finding category must be bug, security, regression, test_gap, or maintainability");
    }
    const location = yield* validateCodeLocationEffect(rec.success.code_location);
    return {
      title: title.success,
      body: body.success,
      priority: priority.success,
      confidence: confidence.success,
      category: category.success,
      code_location: location,
    };
  });
}

export function validateReviewFinding(raw: unknown): { ok: true; finding: ReviewFinding } | { ok: false; error: string } {
  const outcome = Effect.runSync(Effect.result(validateReviewFindingEffect(raw)));
  return Result.isSuccess(outcome) ? { ok: true, finding: outcome.success } : { ok: false, error: outcome.failure.message };
}

function oneLine(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function validateEvidenceItemEffect(item: unknown): Effect.Effect<string | undefined, ReportValidationError> {
  return Effect.gen(function* () {
    const rec = decodePlainRecord(item);
    if (Result.isFailure(rec)) return yield* failParams("evidence item must be an object");
    const kind = decodeEvidenceKind(rec.success.kind);
    if (Result.isFailure(kind)) return yield* failParams(`unknown evidence kind ${String(rec.success.kind)}`);
    const text = decodeString(rec.success.text);
    if (Result.isFailure(text) || oneLine(text.success).length === 0) {
      return yield* failParams(`evidence ${kind.success} has no text`);
    }
    const maxChars = kind.success === "review-finding" ? REVIEW_FINDING_TEXT_MAX_CHARS : EVIDENCE_TEXT_MAX_CHARS;
    if (text.success.length > maxChars || CONTROL_RE.test(text.success)) {
      return yield* failParams(`evidence ${kind.success} text is too long or has control characters`);
    }
    if (kind.success === "review-verdict") {
      if (reviewVerdictWord(text.success) === null) return yield* failParams("review-verdict text must be ACCEPT or REVISE");
      return text.success;
    }
    if (kind.success === "review-finding") {
      const parsed = decodeUnknownFromJson(text.success);
      if (Result.isFailure(parsed)) return yield* failParams("review-finding text must be valid JSON");
      yield* validateReviewFindingEffect(parsed.success).pipe(
        Effect.mapError((err) => new ReportValidationError({ code: "invalid_params", message: err.message })),
      );
    }
    return undefined;
  });
}

/** The evidence items' problem, or null: a known kind, one bounded line of
 * plain text each, a review-verdict that says ACCEPT or REVISE, and one
 * verdict per report — the `verdict` parameter and every review-verdict item
 * agree. */
function validateEvidenceEffect(evidence: unknown[], verdict: unknown): Effect.Effect<void, ReportValidationError> {
  return Effect.gen(function* () {
    if (evidence.length > MAX_EVIDENCE_ITEMS) return yield* failParams(`at most ${MAX_EVIDENCE_ITEMS} evidence items`);
    const verdictItems: string[] = [];
    for (const item of evidence) {
      const verdictText = yield* validateEvidenceItemEffect(item);
      if (verdictText !== undefined) verdictItems.push(verdictText);
    }
    if (verdict !== undefined && reviewVerdictWord(verdict) === null) {
      return yield* failParams("verdict must be ACCEPT or REVISE");
    }
    const verdicts = new Set([verdict, ...verdictItems].filter((v) => v !== undefined).map(reviewVerdictWord));
    if (verdicts.size > 1) return yield* failParams("the report gives two different verdicts; give one, ACCEPT or REVISE");
  });
}

function summaryError(rawSummary: unknown): string | null {
  const decoded = decodeString(rawSummary);
  const summary = Result.isSuccess(decoded) ? decoded.success : "";
  if (oneLine(summary).length === 0) return "summary must say what happened, in one or two sentences";
  if (summary.length > SUMMARY_MAX_CHARS) return `summary is over ${SUMMARY_MAX_CHARS} characters`;
  if (CONTROL_RE.test(summary)) return "summary contains control characters";
  if (/^(done|ok|finished|complete|completed)\.?$/i.test(oneLine(summary))) {
    return "summary must describe what was done, not just say done";
  }
  return null;
}

function shortTextListError(name: string, list: unknown, max: number): string | null {
  if (list === undefined) return null;
  if (!Array.isArray(list) || list.length > max) return `${name} must be a list of at most ${max}`;
  for (const entry of list) {
    const decoded = decodeString(entry);
    if (Result.isFailure(decoded) || decoded.success.length === 0 || decoded.success.length > 300 || CONTROL_RE.test(decoded.success)) {
      return `${name} entries must be short plain text`;
    }
  }
  return null;
}

export function validateReportInputEffect(params: unknown): Effect.Effect<void, ReportValidationError> {
  return Effect.gen(function* () {
    const rec = decodePlainRecord(params);
    if (Result.isFailure(rec)) return yield* failParams("params must be an object");
    const obj = rec.success;
    const status = decodeReportStatus(obj.status);
    if (Result.isFailure(status)) return yield* failParams("status must be done, blocked or incomplete");
    const rawSummary = obj.summary;
    const rawEvidence = obj.evidence;
    const rawVerdict = obj.verdict;
    const rawBlockedOn = obj.blocked_on;
    if (rawEvidence !== undefined && !Array.isArray(rawEvidence)) return yield* failParams("evidence must be a list");
    const evidence = Array.isArray(rawEvidence) ? rawEvidence : [];
    const sumErr = summaryError(rawSummary);
    if (sumErr) return yield* failParams(sumErr);
    yield* validateEvidenceEffect(evidence, rawVerdict);
    const listErr =
      shortTextListError("references", obj.references, MAX_REFERENCES) ??
      shortTextListError("next_steps", obj.next_steps, MAX_NEXT_STEPS);
    if (listErr) return yield* failParams(listErr);
    if (rawBlockedOn !== undefined) {
      const blockedDecoded = decodeString(rawBlockedOn);
      if (Result.isFailure(blockedDecoded) || blockedDecoded.success.length > 300 || CONTROL_RE.test(blockedDecoded.success)) {
        return yield* failParams("blocked_on must be short plain text");
      }
    }
    if (status.success === "blocked" && !rawBlockedOn && !oneLine(String(rawSummary)).toLowerCase().includes("block")) {
      return yield* failParams("a blocked report must say what it is blocked on (blocked_on)");
    }
    if (status.success === "done" && evidence.length + (rawVerdict === undefined ? 0 : 1) === 0) {
      return yield* failParams("a done report needs at least one evidence item (tests-run, changed-files, commands-run, …)");
    }
  });
}

/** Reject anything that could not be logged as plain text. */
export function validateReportInput(params: unknown): { ok: true } | { ok: false; error: string } {
  const outcome = Effect.runSync(Effect.result(validateReportInputEffect(params)));
  return Result.isSuccess(outcome) ? { ok: true } : { ok: false, error: outcome.failure.message };
}

export function buildReport(
  params: {
    status: ReportStatus;
    summary: string;
    evidence?: { kind: EvidenceKind; text: string }[];
    references?: string[];
    next_steps?: string[];
    blocked_on?: string;
    verdict?: ReviewVerdict;
  },
  context: {
    pane_id: string;
    seq: number;
    at: string;
    cwd: string;
    session_path: string | null;
    mission_file: string | null;
    goal?: TaskReport["goal"];
    fence?: StageFence | null;
    first_report: boolean;
    run_evidence?: RunEvidenceRecord;
    provenance?: Provenance;
    usage?: ReportUsage;
    prompt?: ReportPrompt;
  },
): TaskReport {
  const p = context.provenance;
  const given = (params.evidence ?? []).map((e) => ({ kind: e.kind, text: oneLine(e.text) }));
  const verdict = reviewVerdictWord(params.verdict) ?? given.map((e) => (e.kind === "review-verdict" ? reviewVerdictWord(e.text) : null)).find((v) => v !== null) ?? null;
  const evidence = verdict
    ? [{ kind: "review-verdict" as const, text: verdict }, ...given.filter((e) => e.kind !== "review-verdict")].slice(0, MAX_EVIDENCE_ITEMS)
    : given;
  return {
    schema: "vulpine.agent-report/v1",
    pane_id: context.pane_id,
    seq: context.seq,
    at: context.at,
    status: params.status,
    summary: oneLine(params.summary),
    evidence,
    references: (params.references ?? []).map(oneLine),
    next_steps: (params.next_steps ?? []).map(oneLine),
    blocked_on: params.blocked_on ? oneLine(params.blocked_on) : null,
    cwd: context.cwd,
    agent: "pi",
    session_path: context.session_path,
    mission_file: context.mission_file,
    goal: context.goal ?? null,
    first_report: context.first_report,
    ...(context.run_evidence ? { run_evidence: context.run_evidence } : {}),
    ...(p
      ? {
          mission: p.mission,
          head_sha: p.head_sha,
          base_sha: p.base_sha,
          dirty: p.dirty,
          dirty_paths: p.dirty_paths,
          agent_kind: "pi" as const,
          provider: p.provider,
          model: p.model,
          handoff: p.handoff,
        }
      : {}),
    ...(verdict ? { review_verdict: verdict } : {}),
    ...(context.fence ? { fence: context.fence } : {}),
    ...(context.usage ? { usage: context.usage } : {}),
    ...(context.prompt ? { prompt: context.prompt } : {}),
  };
}

/** `<mission>.goal.json` beside the mission file, bounded and shape-checked. */
export function parseGoalRecord(raw: string): TaskReport["goal"] {
  const parsed = decodePlainRecordFromJson(raw);
  if (Result.isFailure(parsed)) return null;
  const obj = parsed.success;
  const objective = decodeString(obj.objective);
  if (obj.schema !== "herdr.goal/v1" || Result.isFailure(objective) || !objective.success.trim()) return null;
  const list = (value: unknown): string[] =>
    Array.isArray(value)
      ? value
          .filter((v): v is string => Result.isSuccess(decodeString(v)) && v.length > 0)
          .map((v) => v.slice(0, 300))
          .slice(0, 12)
      : [];
  return { objective: objective.success.slice(0, 400), acceptance: list(obj.acceptance), constraints: list(obj.constraints) };
}

const STAGE_NONCE_RE = /^f-[0-9a-f]{16}$/;
const FENCE_LINE_RE = /^Report fence: (f-[0-9a-f]{16}) attempt (\d{1,3})\b/m;

/** The stage fence: the goal sidecar's `fence` first, else the mission's
 * fence line; null without one. */
export function parseStageFence(goalRaw: string | null, missionRaw: string | null): StageFence | null {
  if (goalRaw) {
    const parsedGoal = decodePlainRecordFromJson(goalRaw);
    if (Result.isSuccess(parsedGoal)) {
      const parsedFence = decodeStageFence(parsedGoal.success.fence);
      if (Result.isSuccess(parsedFence) && STAGE_NONCE_RE.test(parsedFence.success.nonce)) return parsedFence.success;
    }
  }
  const m = missionRaw ? FENCE_LINE_RE.exec(missionRaw.slice(0, 4096)) : null;
  return m ? { nonce: m[1], attempt: Number(m[2]) } : null;
}

export function goalFileForMission(missionFile: string | null): string | null {
  if (!missionFile || !missionFile.endsWith(".md")) return null;
  return `${missionFile.slice(0, -3)}.goal.json`;
}

const SHA_RE = /^[0-9a-f]{40}(?:[0-9a-f]{24})?$/;

export function handoffsLedger(home = os.homedir()): string {
  return process.env.VULPINE_HANDOFFS_LEDGER || path.join(stateRoot(home), "herdr-handoffs.jsonl");
}

/** The latest `prepare` row of the handoffs ledger whose worktree
 * holds `cwd` (both real paths). `base_sha` only when the row recorded a
 * resolved sha: null, never a guess. */
export function handoffForCwd(ledgerText: string, cwd: string): Handoff | null {
  let found: Handoff | null = null;
  for (const line of ledgerText.split("\n")) {
    if (!line.trim()) continue;
    const parsed = decodePlainRecordFromJson(line);
    if (Result.isFailure(parsed)) continue;
    const row = parsed.success;
    const rowPath = decodeString(row.path);
    const rowName = decodeString(row.name);
    if (row.action !== "prepare" || Result.isFailure(rowPath) || Result.isFailure(rowName)) continue;
    const root = rowPath.success.replace(/\/+$/, "");
    if (!root) continue;
    if (cwd !== root && !cwd.startsWith(`${root}/`)) continue;
    const baseRaw = decodeString(row.base_sha);
    const fallbackBase = decodeString(row.base);
    const base = Result.isSuccess(baseRaw) ? baseRaw.success : Result.isSuccess(fallbackBase) ? fallbackBase.success : null;
    const branch = decodeString(row.branch);
    found = {
      name: rowName.success,
      branch: Result.isSuccess(branch) ? branch.success : null,
      path: rowPath.success,
      base_sha: base !== null && SHA_RE.test(base) ? base : null,
    };
  }
  return found;
}

const MISSION_SLUG_MAX = 120;

function safeSlug(text: string): string {
  return text
    .replace(/[^A-Za-z0-9._-]+/g, "-")
    .replace(/^[-._]+|[-._]+$/g, "")
    .slice(0, MISSION_SLUG_MAX);
}

/** The by-mission file's name: the mission file's stem (the dispatcher's
 * unique name-id), else the handoff worktree's name, else the pane and the
 * time this pi started — never anything that can climb out of the dir. */
export function missionSlug(missionFile: string | null, handoff: Handoff | null, paneStem: string, startedAt: string): string {
  const fromFile = missionFile ? safeSlug(path.basename(missionFile).replace(/\.md$/, "")) : "";
  if (fromFile) return fromFile;
  const fromHandoff = handoff ? safeSlug(handoff.name) : "";
  if (fromHandoff) return fromHandoff;
  const stamp = startedAt.replace(/\.\d+/, "").replace(/[-:]/g, "");
  return `${paneStem}-${safeSlug(stamp)}`;
}

const GIT_BIN = existsSync("/usr/bin/git") ? "/usr/bin/git" : "git";

function gitOut(cwd: string, args: string[]): Promise<string | null> {
  return new Promise((resolve) => {
    execFile(
      GIT_BIN,
      ["--no-optional-locks", "-C", cwd, ...args],
      { timeout: 10_000, maxBuffer: 4 * 1024 * 1024, env: { ...process.env, GIT_TERMINAL_PROMPT: "0", LC_ALL: "C" } },
      (error, stdout) => resolve(error ? null : String(stdout)),
    );
  });
}

type GitProvenanceResult = { head_sha: string | null; dirty: boolean | null; dirty_paths: number | null; git_toplevel: string | null };

function parseDirtyPaths(status: string | null): number | null {
  if (status === null) return null;
  let paths = 0;
  const entries = status.split("\0");
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i];
    if (!entry) continue;
    paths += 1;
    if (entry[0] === "R" || entry[0] === "C") i += 1; // the original path follows as its own entry
  }
  return paths;
}

function readGitProvenanceLive(cwd: string): Effect.Effect<GitProvenanceResult> {
  return Effect.gen(function* () {
    const [rawHead, status, rawTop] = yield* Effect.all(
      [
        Effect.promise(() => gitOut(cwd, ["rev-parse", "--verify", "--quiet", "HEAD"])),
        Effect.promise(() => gitOut(cwd, ["status", "--porcelain=v1", "-z", "--untracked-files=all"])),
        Effect.promise(() => gitOut(cwd, ["rev-parse", "--show-toplevel"])),
      ],
      { concurrency: "unbounded" },
    );
    const head = rawHead?.trim() ?? "";
    const paths = parseDirtyPaths(status);
    return {
      head_sha: SHA_RE.test(head) ? head : null,
      dirty: paths === null ? null : paths > 0,
      dirty_paths: paths,
      git_toplevel: rawTop?.trim() || null,
    };
  });
}

export class ReportStoreService extends Context.Service<
  ReportStoreService,
  {
    readonly writeReport: (
      dir: string,
      stem: string,
      report: TaskReport,
      mission?: string,
    ) => Effect.Effect<{ latest: string; history: string }, ReportStorageError>;
    readonly appendRoom: (file: string, row: JsonRecord) => Effect.Effect<void, ReportStorageError>;
    readonly gitProvenance: (cwd: string) => Effect.Effect<GitProvenanceResult>;
  }
>()("vulpine/vulpine-report/ReportStoreService") {}

export function gitProvenanceEffect(cwd: string): Effect.Effect<GitProvenanceResult, never, ReportStoreService> {
  return Effect.gen(function* () {
    const store = yield* ReportStoreService;
    return yield* store.gitProvenance(cwd);
  });
}

/** HEAD, the dirty flag and how many paths are changed (tracked or untracked)
 * in the agent's worktree at submit; nulls when cwd is not a checkout. */
export async function gitProvenance(cwd: string): Promise<GitProvenanceResult> {
  return Effect.runPromise(gitProvenanceEffect(cwd).pipe(Effect.provide(reportStoreLive)));
}

/** `w1:pJ` → `w1_pJ` — a pane id is the only thing that names the file. */
export function reportFileStem(paneId: string): string | null {
  if (!HERDR_PANE_ID_RE.test(paneId)) return null;
  return paneId.replace(":", "_");
}

/** The state folder under `home`: `~/.local/state/vulpine`. */
export function stateRoot(home = os.homedir()): string {
  return path.join(home, ".local", "state", "vulpine");
}

export function reportDir(home = os.homedir()): string {
  return process.env.VULPINE_AGENT_REPORT_DIR || path.join(stateRoot(home), "agent-reports");
}

/** The agents' room on this host: an append-only log with one line per submitted report. */
export function roomFile(home = os.homedir()): string {
  return process.env.VULPINE_ROOM_FILE || path.join(home, ".local/state/vulpine/herdr-room.jsonl");
}

export const ROOM_TEXT_MAX_CHARS = 300;

/** The room line for a report: who, what status, the summary (and
 * what a blocked agent is blocked on), bounded — never evidence, paths or
 * references, which stay in the report file. */
export function roomRowForReport(report: TaskReport): JsonRecord {
  let text = `${report.status}: ${report.summary}`;
  if (report.status === "blocked" && report.blocked_on) text += ` — blocked on: ${report.blocked_on}`;
  if (text.length > ROOM_TEXT_MAX_CHARS) text = `${text.slice(0, ROOM_TEXT_MAX_CHARS - 1)}…`;
  return {
    at: report.at,
    from: `pi:${report.pane_id}`,
    kind: "report",
    status: report.status,
    seq: report.seq,
    cwd: report.cwd,
    text,
  };
}

async function appendRoomRow(file: string, row: JsonRecord): Promise<void> {
  await fs.mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
  await appendFileNoFollow(file, `${JSON.stringify(row)}\n`);
}

function isSafeMissionPath(candidate: string): boolean {
  return /^\/[^\s]+\.md$/.test(candidate) && !CONTROL_RE.test(candidate) && !candidate.split("/").includes("..");
}

/** The mission file pointer, if this pi was started with one
 * ("Your mission is in the file /…/herdr-missions/name-id.md — …"). */
export function missionFileFromArgv(argv: readonly string[]): string | null {
  for (const arg of argv) {
    if (typeof arg !== "string") continue;
    const m = /Your mission is in the file (\/[^\s]+\.md)/.exec(arg);
    if (m && isSafeMissionPath(m[1])) return m[1];
  }
  return null;
}

/** The mission named in the pane's environment (VULPINE_STAGE_MISSION),
 * so a carrier knows its mission without reading `ps`; null when unset or not
 * an absolute `.md` path. */
export function stageMissionFromEnv(env: NodeJS.ProcessEnv = process.env): string | null {
  const value = env.VULPINE_STAGE_MISSION;
  return typeof value === "string" && isSafeMissionPath(value) ? value : null;
}

function isSafeReportName(name: string): boolean {
  return /^[A-Za-z0-9._-]+$/.test(name) && name !== "." && name !== "..";
}

async function writeReportFilesFs(dir: string, stem: string, report: TaskReport, mission?: string): Promise<{ latest: string; history: string }> {
  await fs.mkdir(dir, { recursive: true, mode: 0o700 });
  await fs.chmod(dir, 0o700);
  const latest = path.join(dir, `${stem}.json`);
  const history = path.join(dir, `${stem}.jsonl`);
  const tmp = `${latest}.${process.pid}.${randomBytes(8).toString("hex")}.tmp`;
  const tmpHandle = await fs.open(tmp, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW, 0o600);
  try {
    await tmpHandle.chmod(0o600);
    await tmpHandle.writeFile(`${JSON.stringify(report, null, 2)}\n`, "utf8");
  } finally {
    await tmpHandle.close();
  }
  await fs.rename(tmp, latest);
  await appendFileNoFollow(history, `${JSON.stringify(report)}\n`);
  if (mission) {
    const missionDir = path.join(dir, "by-mission");
    await fs.mkdir(missionDir, { recursive: true, mode: 0o700 });
    await appendFileNoFollow(path.join(missionDir, `${mission}.jsonl`), `${JSON.stringify(report)}\n`);
  }
  return { latest, history };
}

export const reportStoreLive: Layer.Layer<ReportStoreService> = Layer.succeed(ReportStoreService, {
  writeReport: (dir, stem, report, mission) =>
    Effect.gen(function* () {
      if (!isSafeReportName(stem)) {
        return yield* Effect.fail(new ReportStorageError({ code: "invalid_name", message: `invalid report stem: ${stem}` }));
      }
      if (mission !== undefined && mission !== "" && !isSafeReportName(mission)) {
        return yield* Effect.fail(new ReportStorageError({ code: "invalid_name", message: `invalid mission slug: ${mission}` }));
      }
      return yield* Effect.tryPromise({
        try: () => writeReportFilesFs(dir, stem, report, mission),
        catch: (error) => new ReportStorageError({ code: "write_failed", message: error instanceof Error ? error.message : String(error) }),
      });
    }),
  appendRoom: (file, row) =>
    Effect.tryPromise({
      try: () => appendRoomRow(file, row),
      catch: (error) => new ReportStorageError({ code: "room_failed", message: error instanceof Error ? error.message : String(error) }),
    }),
  gitProvenance: readGitProvenanceLive,
});

export function writeReportFilesEffect(
  dir: string,
  stem: string,
  report: TaskReport,
  mission?: string,
): Effect.Effect<{ latest: string; history: string }, ReportStorageError, ReportStoreService> {
  return Effect.gen(function* () {
    const store = yield* ReportStoreService;
    return yield* store.writeReport(dir, stem, report, mission);
  });
}

export async function runReportEffectOrThrow<A, E extends { readonly message: string }>(
  effect: Effect.Effect<A, E>,
): Promise<A> {
  const outcome = await Effect.runPromise(Effect.result(effect));
  if (Result.isSuccess(outcome)) return outcome.success;
  throw new Error(outcome.failure.message);
}

export function writeReportFiles(dir: string, stem: string, report: TaskReport, mission?: string): Promise<{ latest: string; history: string }> {
  return runReportEffectOrThrow(writeReportFilesEffect(dir, stem, report, mission).pipe(Effect.provide(reportStoreLive)));
}

export function enabled(env: NodeJS.ProcessEnv = process.env): boolean {
  return Result.isSuccess(decodeHerdrPaneGate({ HERDR_ENV: env.HERDR_ENV, HERDR_PANE_ID: env.HERDR_PANE_ID }));
}

export function developerPathDirs(home: string, user: string): string[] {
  const safeUser = /^[A-Za-z0-9._-]+$/.test(user) && user !== "." && user !== ".." ? user : null;
  return [
    path.join(home, ".local/bin"),
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    path.join(home, ".nix-profile/bin"),
    ...(safeUser ? [`/etc/profiles/per-user/${safeUser}/bin`] : []),
    "/run/current-system/sw/bin",
    "/nix/var/nix/profiles/default/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    path.join(home, ".local/share/mise/shims"),
    path.join(home, ".cargo/bin"),
  ];
}

export function developerPath(current: string, dirs: string[], exists: (dir: string) => boolean): string {
  const entries = current.split(path.delimiter).filter(Boolean);
  const seen = new Set(entries);
  for (const dir of dirs) {
    if (seen.has(dir) || !exists(dir)) continue;
    entries.push(dir);
    seen.add(dir);
  }
  return entries.join(path.delimiter);
}

/** pi's `ctx.model` / `model_select` model (pi-ai `Model`: id, provider). */
function modelOf(model: any): { provider: string | null; model: string | null } {
  const text = (value: unknown) => (typeof value === "string" && value && value.length <= 200 ? value : null);
  return { provider: text(model?.provider), model: text(model?.id) };
}


export type TurnOutcome = "succeeded" | "failed" | "canceled" | "truncated" | "none";
export const MODEL_ERROR_CLASSES = ["quota", "auth", "network", "context", "other"] as const;
export type ModelErrorClass = (typeof MODEL_ERROR_CLASSES)[number];
export type TurnEnd = { outcome: TurnOutcome; stop_reason: string | null; error_class: ModelErrorClass | null; error: string | null };

/** The most reminder turns a mission pane sends itself before the typed closure. */
export const MAX_REPORT_REMINDERS = 1;
/** The resumes a mission pane sends itself after a transient (network-class) provider
 * error, and how long it waits first: pi's own retry is spent by agent_settled,
 * so the resume waits out a short outage instead of ending the stage at once. */
export const MAX_TRANSIENT_RESUMES = 1;
export const TRANSIENT_RESUME_MS = 120_000;
export const TRANSIENT_RESUME_TEXT =
  "The last model call failed with a transient provider error (a connection drop, an overload or a rate limit). " +
  "Continue the mission from where you stopped; when it is finished, call submit_task_report.";
export const TURN_TOKEN_SOURCE = "vulpine-report";
export const REPORT_REMINDER =
  "Your mission is not reported yet. Call submit_task_report now: status done (with evidence), blocked " +
  "(say blocked_on: what you need from the operator), or incomplete (what is unfinished and which checks you did not run). " +
  "If work is left that you can do, do it first, then report.";

const AUTH_RE = /\b40[13]\b|unauthori[sz]ed|invalid[ _-]?(api|x-api|access)?[ _-]?key|authenticat|forbidden|permission denied|oauth|token (has )?expired|not logged in|login required/i;
const QUOTA_RE = /insufficient_quota|\bquota\b|billing|credit balance|usage limit|exceeded your current|payment required|\b402\b|out of credits/i;
const CONTEXT_RE = /context[ _](length|window)|maximum context|too many tokens|prompt is too long|context_length_exceeded/i;
const NETWORK_RE =
  /\b429\b|rate.?limit|overloaded|\b5\d\d\b|connection (error|reset|refused|closed)|fetch failed|socket hang up|econnreset|etimedout|enotfound|eai_again|network|timed? ?out|stream ended|terminated|service unavailable|bad gateway/i;

/** The failure's class: the diagnostics' error code and name first, then the prose message. */
export function modelErrorClass(message: any): ModelErrorClass {
  const diag = Array.isArray(message?.diagnostics) ? message.diagnostics : [];
  const coded = diag.flatMap((d: any) => [d?.error?.code, d?.error?.name, d?.code]).filter((v: unknown) => typeof v === "string" || typeof v === "number");
  const text = [...coded.map(String), typeof message?.errorMessage === "string" ? message.errorMessage : ""].join(" ");
  if (AUTH_RE.test(text)) return "auth";
  if (QUOTA_RE.test(text)) return "quota";
  if (CONTEXT_RE.test(text)) return "context";
  if (NETWORK_RE.test(text)) return "network";
  return "other";
}

const TURN_ANSI_RE = new RegExp(`${String.fromCharCode(0x1b)}(?:\\[[0-9;?]*[ -/]*[@-~]|\\][^${String.fromCharCode(0x07, 0x1b)}]*(?:${String.fromCharCode(0x07)}|${String.fromCharCode(0x1b)}\\\\))`, "g");
const CONTROL_STRIP_RE = new RegExp(CONTROL_RE.source, "gu");

function sanitizeTurnError(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = oneLine(raw.replace(TURN_ANSI_RE, "").replace(CONTROL_STRIP_RE, " "))
    .replace(SECRET_RE, "$1***")
    .replace(RAW_SECRET_RE, "***");
  return cleaned.length > 0 ? cleaned.slice(0, 200) : null;
}

function settledTurnEnd(last: TurnEnd | null, event: unknown): TurnEnd {
  const end = last ?? turnEnd([]);
  if (event && typeof event === "object" && ownProp(event, "aborted") === true) {
    return { outcome: "canceled", stop_reason: end.stop_reason ?? "aborted", error_class: null, error: null };
  }
  return end;
}

/** The agent run's end, from agent_end's messages: the last assistant message's stopReason. */
export function turnEnd(messages: unknown): TurnEnd {
  const list = Array.isArray(messages) ? messages : [];
  const last = [...list].reverse().find((m: any) => m && typeof m === "object" && m.role === "assistant");
  if (!last) return { outcome: "none", stop_reason: null, error_class: null, error: null };
  const stop = typeof last.stopReason === "string" ? last.stopReason : null;
  const errorText = sanitizeTurnError(last.errorMessage);
  if (stop === "error" && !/\babort/i.test(errorText ?? "")) return { outcome: "failed", stop_reason: stop, error_class: modelErrorClass(last), error: errorText };
  if (stop === "error" || stop === "aborted" || stop === "toolUse") return { outcome: "canceled", stop_reason: stop, error_class: null, error: null };
  if (stop === "length") return { outcome: "truncated", stop_reason: stop, error_class: null, error: null };
  return { outcome: stop === "stop" ? "succeeded" : "none", stop_reason: stop, error_class: null, error: null };
}

/** `herdr pane report-metadata` argv for the turn tokens (names stay under herdr's 32 bytes). */
export function turnTokenArgs(paneId: string, p: { turn: number; outcome: TurnOutcome | "running"; atMs: number; errorClass: ModelErrorClass | null; fence: StageFence | null }, seq: number): string[] {
  const args = ["pane", "report-metadata", "--source", TURN_TOKEN_SOURCE, "--seq", String(seq)];
  args.push("--token", `vulpine_turn=${p.turn}`, "--token", `vulpine_turn_outcome=${p.outcome}`, "--token", `vulpine_turn_at=${Math.floor(p.atMs / 1000)}`);
  if (p.errorClass) args.push("--token", `vulpine_turn_error=${p.errorClass}`);
  else args.push("--clear-token", "vulpine_turn_error");
  if (p.fence) args.push("--token", `vulpine_fence=${p.fence.nonce}`);
  args.push(paneId);
  return args;
}

export type SettleAction =
  | { kind: "none" }
  | { kind: "remind" }
  /** One resume after a transient provider error. */
  | { kind: "resume" }
  | { kind: "close"; params: { status: "incomplete"; summary: string; blocked_on: string; evidence?: { kind: EvidenceKind; text: string }[] } };

const REMINDERS_LINE_RE = /^Report reminders: (\d)\b/m;
const MAX_REPORT_REMINDERS_BOUND = 3;

const ReportRemindersBudgetSchema = Schema.Int.check(Schema.makeFilter((n) => n >= 0 && n <= MAX_REPORT_REMINDERS_BOUND));
const decodeReportRemindersBudget = Schema.decodeUnknownResult(ReportRemindersBudgetSchema);

/** The record's reminder budget the dispatch staged: the goal sidecar's
 * `report_reminders` first, else the mission's `Report reminders:` line;
 * null = none named (MAX_REPORT_REMINDERS applies). 0 to 3. */
export function parseReportReminders(goalRaw: string | null, missionRaw: string | null): number | null {
  if (goalRaw) {
    const parsedGoal = decodePlainRecordFromJson(goalRaw);
    if (Result.isSuccess(parsedGoal)) {
      const n = decodeReportRemindersBudget(parsedGoal.success.report_reminders);
      if (Result.isSuccess(n)) return n.success;
    }
  }
  const m = missionRaw ? REMINDERS_LINE_RE.exec(missionRaw.slice(0, 4096)) : null;
  if (!m) return null;
  const parsed = decodeReportRemindersBudget(Number(m[1]));
  return Result.isSuccess(parsed) ? parsed.success : null;
}

function clampBudget(value: number | null | undefined, fallback: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.max(0, Math.min(MAX_REPORT_REMINDERS_BOUND, Math.floor(value)));
}

function failedSettleAction(end: TurnEnd, resumes: number, maxResumes: number, model: string | null): SettleAction {
  const cls = end.error_class ?? "other";
  if (cls === "network" && resumes < maxResumes) return { kind: "resume" };
  const afterResumes = resumes > 0 ? ` (after ${resumes === 1 ? "one resume" : `${resumes} resumes`})` : "";
  return {
    kind: "close",
    params: {
      status: "incomplete",
      summary: `The model call failed (${cls}) and the turn ended with no report${afterResumes}.`,
      blocked_on: `model_error:${cls}${model ? ` (${model})` : ""}`,
      ...(end.error ? { evidence: [{ kind: "manual-notes" as const, text: `last error: ${end.error}` }] } : {}),
    },
  };
}

/** What a mission pane does at agent_settled when nothing reported for it yet.
 * `max_reminders`: the record's budget, absent = MAX_REPORT_REMINDERS. */
export function settleAction(p: {
  mission: boolean;
  reported: boolean;
  closed: boolean;
  end: TurnEnd;
  reminders: number;
  model: string | null;
  max_reminders?: number | null;
  /** Resumes already sent after a transient error, and the budget (absent = MAX_TRANSIENT_RESUMES). */
  resumes?: number;
  max_resumes?: number;
}): SettleAction {
  if (!p.mission || p.reported || p.closed) return { kind: "none" };
  const { end } = p;
  if (end.outcome === "failed") {
    return failedSettleAction(end, nonNegInt(p.resumes), clampBudget(p.max_resumes, MAX_TRANSIENT_RESUMES), p.model);
  }
  if (end.outcome !== "succeeded" && end.outcome !== "truncated") return { kind: "none" };
  const budget = clampBudget(p.max_reminders, MAX_REPORT_REMINDERS);
  if (nonNegInt(p.reminders) < budget) return { kind: "remind" };
  const after = budget === 0 ? "with no reminder" : budget === 1 ? "after one reminder" : `after ${budget} reminders`;
  return {
    kind: "close",
    params: { status: "incomplete", summary: `The agent stopped without a report ${after}.`, blocked_on: "no_report_after_reminder" },
  };
}

/** The production token writer: HERDR_BIN_PATH when herdr set it (absolute), else nothing; never throws. */
function herdrMetadataWriter(env: NodeJS.ProcessEnv = process.env): ((args: string[]) => Promise<void>) | null {
  const bin = env.HERDR_BIN_PATH;
  if (!bin || !path.isAbsolute(bin)) return null;
  return (args) =>
    new Promise<void>((resolve) => {
      execFile(bin, args, { timeout: 5_000, maxBuffer: 64 * 1024 }, () => resolve());
    });
}

export function parseMaxTurns(goalRaw: string | null): number | null {
  if (!goalRaw) return null;
  const parsedGoal = decodePlainRecordFromJson(goalRaw);
  if (Result.isFailure(parsedGoal)) return null;
  const decoded = decodePositiveInt(parsedGoal.success.max_turns);
  return Result.isSuccess(decoded) ? decoded.success : null;
}

export type UsageAccumulator = {
  turns: number;
  assistant_messages: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cost_usd: number;
  explicit_class: UsageClass | null;
};

export function emptyUsageAccumulator(): UsageAccumulator {
  return {
    turns: 0,
    assistant_messages: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    cost_usd: 0,
    explicit_class: null,
  };
}

const nonNegInt = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) && v >= 0 ? Math.floor(v) : 0);
const nonNegNum = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : 0);
const CLASS_RANK: Record<UsageClass, number> = { floor: 5, estimate: 4, metered: 3, plan_covered: 2, unrated: 1 };

export function recordMessageUsage(acc: UsageAccumulator, message: unknown): void {
  if (!message || typeof message !== "object" || ownProp(message, "role") !== "assistant") return;
  acc.assistant_messages += 1;
  const u = ownProp(message, "usage");
  if (!u || typeof u !== "object") return;
  acc.input_tokens += nonNegInt(ownProp(u, "input") ?? ownProp(u, "input_tokens"));
  acc.output_tokens += nonNegInt(ownProp(u, "output") ?? ownProp(u, "output_tokens"));
  acc.cache_read_tokens += nonNegInt(ownProp(u, "cacheRead") ?? ownProp(u, "cache_read_tokens") ?? ownProp(u, "cache_read_input_tokens"));
  acc.cache_write_tokens += nonNegInt(ownProp(u, "cacheWrite") ?? ownProp(u, "cache_write_tokens") ?? ownProp(u, "cache_creation_input_tokens"));
  const rawCost = ownProp(u, "cost");
  const cost = nonNegNum((rawCost && typeof rawCost === "object" ? ownProp(rawCost, "total") : undefined) ?? ownProp(u, "cost_usd"));
  acc.cost_usd = Math.round((acc.cost_usd + cost) * 1e9) / 1e9;
  const cls = decodeUsageClass(ownProp(u, "class") ?? ownProp(u, "cost_class"));
  if (Result.isSuccess(cls) && (acc.explicit_class === null || CLASS_RANK[cls.success] > CLASS_RANK[acc.explicit_class])) {
    acc.explicit_class = cls.success;
  }
}

export function summarizeUsage(acc: UsageAccumulator): ReportUsage | undefined {
  if (acc.turns === 0 && acc.assistant_messages === 0) return undefined;
  let usageClass: UsageClass;
  if (acc.explicit_class === "floor" || acc.explicit_class === "estimate") usageClass = acc.explicit_class;
  else if (acc.cost_usd > 0) usageClass = "metered";
  else if (acc.explicit_class !== null) usageClass = acc.explicit_class;
  else usageClass = "unrated";
  return {
    turns: acc.turns,
    input_tokens: acc.input_tokens,
    output_tokens: acc.output_tokens,
    cache_read_tokens: acc.cache_read_tokens,
    cache_write_tokens: acc.cache_write_tokens,
    cost_usd: acc.cost_usd,
    class: usageClass,
  };
}

export function isSubagentEnv(env: NodeJS.ProcessEnv = process.env): boolean {
  return env.PI_SUBAGENT === "true" || Boolean(env.PI_CHILD_SESSION);
}

export function extractPromptFacts(event: any): ReportPrompt | null {
  if (!event || typeof event !== "object") return null;
  const opts = event.systemPromptOptions && typeof event.systemPromptOptions === "object" ? event.systemPromptOptions : null;
  if (!opts && typeof event.systemPrompt !== "string") return null;
  const rawFiles = Array.isArray(opts?.contextFiles) ? opts.contextFiles : [];
  const context_files: PromptContextFile[] = rawFiles
    .filter((f: any) => f && typeof f.path === "string")
    .map((f: any) => ({
      path: f.path,
      chars: typeof f.content === "string" ? f.content.length : nonNegInt(f.chars),
    }));
  const rawTools = Array.isArray(opts?.selectedTools) ? opts.selectedTools : Array.isArray(opts?.tools) ? opts.tools : [];
  const tools = rawTools.filter((t: unknown): t is string => typeof t === "string" && t.length > 0);
  const forced = (typeof opts?.forceSystemPrompt === "string" && opts.forceSystemPrompt.length > 0) || opts?.forced === true;
  const system_prompt_chars =
    typeof event.systemPrompt === "string"
      ? event.systemPrompt.length
      : typeof opts?.forceSystemPrompt === "string"
        ? opts.forceSystemPrompt.length
        : 0;
  return { context_files, tools, system_prompt_chars, forced };
}

export type VulpineReportDeps = {
  /** Runs `herdr <args>` (the turn tokens); absent = HERDR_BIN_PATH's herdr. */
  herdrMetadata?: ((args: string[]) => Promise<void>) | null;
  /** The resume budget after a transient error (absent = MAX_TRANSIENT_RESUMES; 0 = close at once). */
  maxTransientResumes?: number;
  /** Schedules the resume (absent = an unref'd setTimeout of TRANSIENT_RESUME_MS). */
  scheduleResume?: (run: () => void) => void;
  /** Optional turn cap overriding goal sidecar's max_turns. */
  maxTurns?: number | null;
  /** Optional Effect v4 ReportStoreService layer override (defaults to reportStoreLive). */
  reportStore?: Layer.Layer<ReportStoreService>;
};

function persistReportEffect(
  report: TaskReport,
  stem: string,
  mission: string,
): Effect.Effect<"posted" | "not_posted", ReportStorageError, ReportStoreService> {
  return Effect.gen(function* () {
    const store = yield* ReportStoreService;
    yield* store.writeReport(reportDir(), stem, report, mission);
    return yield* store.appendRoom(roomFile(), roomRowForReport(report)).pipe(
      Effect.as("posted" as const),
      Effect.catch(() => Effect.succeed("not_posted" as const)),
    );
  });
}

async function settleReportRead<T>(promise: Promise<T>, fallback: T): Promise<T> {
  try {
    return await promise;
  } catch {
    return fallback;
  }
}

export default function vulpineReport(pi: any, deps: VulpineReportDeps = {}): void {
  if (!enabled()) return;
  const home = process.env.HOME || os.homedir();
  const user = process.env.USER || os.userInfo().username;
  process.env.PATH = developerPath(process.env.PATH ?? "", developerPathDirs(home, user), existsSync);
  const paneId = process.env.HERDR_PANE_ID ?? "";
  if (!paneId) return;
  const stem = reportFileStem(paneId);
  if (!stem) return;
  let seq = 0;
  let sessionPath: string | null = null;
  const startedAt = new Date().toISOString();
  let selectedModel: { provider: string | null; model: string | null } = { provider: null, model: null };
  const missionFile = missionFileFromArgv(process.argv) ?? stageMissionFromEnv();
  let goal: TaskReport["goal"] = null;
  let fence: StageFence | null = null;
  let maxReminders: number | null = null;
  let maxTurns: number | null = typeof deps.maxTurns === "number" && Number.isInteger(deps.maxTurns) && deps.maxTurns >= 1 ? deps.maxTurns : null;
  const goalFile = goalFileForMission(missionFile);
  if (maxTurns === null && goalFile) {
    try {
      maxTurns = parseMaxTurns(readFileSync(goalFile, "utf8"));
    } catch (err) {
      if (err === null) maxTurns = null;
    }
  }
  const fenceRead = Promise.all([
    goalFile ? settleReportRead(fs.readFile(goalFile, "utf8"), null) : Promise.resolve(null),
    missionFile ? settleReportRead(fs.readFile(missionFile, "utf8"), null) : Promise.resolve(null),
  ]).then(([goalRaw, missionRaw]) => {
    if (goalRaw) goal = parseGoalRecord(goalRaw);
    fence = parseStageFence(goalRaw, missionRaw);
    maxReminders = parseReportReminders(goalRaw, missionRaw);
    if (maxTurns === null && goalRaw) maxTurns = parseMaxTurns(goalRaw);
  });

  const rememberSession = (ctx: any) => {
    try {
      const file = ctx?.sessionManager?.getSessionFile?.();
      if (typeof file === "string" && file.startsWith("/")) sessionPath = file;
    } catch (err) {
      if (err === null) return;
    }
  };
  pi.on("session_start", (_event: unknown, ctx: any) => rememberSession(ctx));
  pi.on("agent_start", (_event: unknown, ctx: any) => rememberSession(ctx));
  pi.on("model_select", (event: any) => {
    const m = modelOf(event?.model);
    if (m.model) selectedModel = m;
  });

  const usageAcc = emptyUsageAccumulator();
  let lastPrompt: ReportPrompt | null = null;
  let closed = false;

  pi.on("before_agent_start", (event: any) => {
    if (isSubagentEnv()) return;
    const facts = extractPromptFacts(event);
    if (facts) lastPrompt = facts;
  });

  pi.on("message_end", (event: any) => {
    recordMessageUsage(usageAcc, event?.message ?? (event?.role ? event : null));
  });

  const evidence = emptyEvidence();
  pi.on("tool_result", (event: any) => {
    try {
      const tool = typeof event?.toolName === "string" ? event.toolName : "";
      if (!tool || tool === "submit_task_report") return;
      const input: JsonRecord = event?.input && typeof event.input === "object" ? event.input : {};
      const output = resultText(event?.content);
      const isError = event?.isError === true;
      const outcome = classifyToolResult(tool, input, isError, output);
      recordOutcome(evidence, outcome, input, { output, isError });
    } catch (err) {
      if (err === null) return;
    }
  });

  const storeLayer = deps.reportStore ?? reportStoreLive;
  const collectProvenanceEffect = (cwd: string, ctx: any): Effect.Effect<Provenance, never, ReportStoreService> =>
    Effect.gen(function* () {
      const git = yield* gitProvenanceEffect(cwd).pipe(
        Effect.catchDefect(() => Effect.succeed({ head_sha: null, dirty: null, dirty_paths: null, git_toplevel: null })),
      );
      const handoff = yield* Effect.tryPromise({
        try: async () => {
          const where = await settleReportRead(fs.realpath(git.git_toplevel ?? cwd), cwd);
          return handoffForCwd(await fs.readFile(handoffsLedger(home), "utf8"), where);
        },
        catch: () => null,
      }).pipe(Effect.catch(() => Effect.succeed(null)));
      const live = modelOf(ctx?.model);
      const model = live.model ? live : selectedModel;
      return {
        mission: missionSlug(missionFile, handoff, stem, startedAt),
        head_sha: git.head_sha,
        base_sha: handoff?.base_sha ?? null,
        dirty: git.dirty,
        dirty_paths: git.dirty_paths,
        provider: model.provider,
        model: model.model,
        handoff,
      };
    });

  const submit = async (params: any, ctx: any) => {
    seq += 1;
    await fenceRead;
    const cwd = process.cwd();
    const usage = summarizeUsage(usageAcc);
    const outcome = await Effect.runPromise(
      Effect.result(
        Effect.gen(function* () {
          const provenance = yield* collectProvenanceEffect(cwd, ctx);
          const report = buildReport(params, {
            pane_id: paneId,
            seq,
            at: new Date().toISOString(),
            cwd,
            session_path: sessionPath,
            mission_file: missionFile,
            goal,
            fence,
            first_report: seq === 1,
            run_evidence: evidenceRecord(evidence),
            provenance,
            ...(usage ? { usage } : {}),
            ...(lastPrompt ? { prompt: lastPrompt } : {}),
          });
          const room = yield* persistReportEffect(report, stem, provenance.mission);
          return { report, room };
        }).pipe(Effect.provide(storeLayer)),
      ),
    );
    if (Result.isFailure(outcome)) {
      return { content: [{ type: "text", text: `report not saved: ${outcome.failure.message}` }], details: { ok: false, error: outcome.failure.message } };
    }
    const { report, room } = outcome.success;
    return {
      content: [{ type: "text", text: `report ${seq} recorded (${report.status}).` }],
      details: {
        ok: true,
        seq,
        status: report.status,
        room,
        ...(usage ? { usage } : {}),
        ...(lastPrompt ? { prompt: lastPrompt } : {}),
      },
    };
  };

  pi.on("turn_start", async (_event: unknown, ctx: any) => {
    if (maxTurns !== null && usageAcc.turns >= maxTurns) {
      if (!closed) {
        closed = true;
        if (typeof ctx?.abort === "function") ctx.abort();
        else if (typeof pi?.abort === "function") pi.abort();
        if (seq === 0) {
          await submit({ status: "incomplete", summary: "turn budget reached", blocked_on: "turn_budget_reached" }, ctx);
        }
      }
      return;
    }
    usageAcc.turns += 1;
  });

  pi.registerTool({
    name: "submit_task_report",
    label: "Submit task report",
    description:
      "Report the outcome of your mission against its objective and acceptance lines. Call it ONCE when " +
      "you are finished, blocked, or stopping short: status done (needs evidence such as " +
      "tests-run or changed-files), blocked (say blocked_on), or incomplete. summary = one or " +
      "two plain sentences in your own words; evidence = what you " +
      "actually ran or changed, not promises. Do not report done for work you did not verify. " +
      "A review gives verdict = ACCEPT (nothing must change) or REVISE (something must be fixed).",
    parameters: SubmitTaskReportParamsSchema,
    async execute(_toolCallId: string, params: any, _signal?: unknown, _onUpdate?: unknown, ctx?: any) {
      const verdict = validateReportInput(params);
      if (!verdict.ok) {
        return { content: [{ type: "text", text: `report refused: ${verdict.error}` }], details: { ok: false, error: verdict.error } };
      }
      return submit(params, ctx);
    },
  });

  if (!missionFile) return;
  const writeTokens = deps.herdrMetadata === undefined ? herdrMetadataWriter() : deps.herdrMetadata;
  let turn = 0;
  let lastEnd: TurnEnd | null = null;
  let reminders = 0;
  let resumes = 0;
  let tokenSeq = 0;
  let pendingResumeTimer: ReturnType<typeof setTimeout> | undefined;
  const clearPendingResume = () => {
    if (pendingResumeTimer !== undefined) {
      clearTimeout(pendingResumeTimer);
      pendingResumeTimer = undefined;
    }
  };
  const stamp = async (outcome: TurnOutcome | "running", errorClass: ModelErrorClass | null) => {
    if (!writeTokens) return;
    await fenceRead;
    const rawNow = Date.now();
    const nowMs = Number.isFinite(rawNow) ? rawNow : 0;
    tokenSeq = Math.max(tokenSeq + 1, nowMs);
    try {
      await writeTokens(turnTokenArgs(paneId, { turn, outcome, atMs: nowMs, errorClass, fence }, tokenSeq));
    } catch (err) {
      if (err === null) return;
    }
  };
  pi.on("agent_start", async () => {
    clearPendingResume();
    turn += 1;
    lastEnd = null;
    await stamp("running", null);
  });
  pi.on("agent_end", (event: any) => {
    lastEnd = turnEnd(event?.messages);
  });
  pi.on("agent_settled", async (event: unknown, ctx: any) => {
    const end = settledTurnEnd(lastEnd, event);
    lastEnd = null;
    const live = modelOf(ctx?.model);
    await fenceRead;
    const action = settleAction({
      mission: true,
      reported: seq > 0,
      closed,
      end,
      reminders,
      model: (live.model ? live : selectedModel).model,
      max_reminders: maxReminders,
      resumes,
      max_resumes: deps.maxTransientResumes,
    });
    const at = turn;
    if (action.kind === "resume") resumes += 1;
    else if (action.kind === "remind") reminders += 1;
    else if (action.kind === "close") {
      clearPendingResume();
      closed = true;
    }
    await stamp(action.kind === "resume" ? "running" : end.outcome, end.error_class);
    if (action.kind === "resume") {
      if (turn !== at || closed || seq > 0) return;
      const run = () => {
        if (turn !== at || closed || seq > 0) return;
        try {
          if (typeof pi.sendMessage === "function") {
            pi.sendMessage({ customType: "vulpine-report-resume", content: TRANSIENT_RESUME_TEXT, display: true }, { triggerTurn: true, deliverAs: "followUp" });
          } else pi.sendUserMessage?.(TRANSIENT_RESUME_TEXT, { deliverAs: "followUp" });
        } catch (err) {
          if (err === null) return;
        }
      };
      if (deps.scheduleResume) deps.scheduleResume(run);
      else {
        clearPendingResume();
        pendingResumeTimer = setTimeout(() => {
          pendingResumeTimer = undefined;
          run();
        }, TRANSIENT_RESUME_MS);
        pendingResumeTimer.unref?.();
      }
    } else if (action.kind === "remind") {
      if (turn !== at || closed || seq > 0) return;
      try {
        if (typeof pi.sendMessage === "function") {
          pi.sendMessage({ customType: "vulpine-report-reminder", content: REPORT_REMINDER, display: true }, { triggerTurn: true, deliverAs: "followUp" });
        } else pi.sendUserMessage?.(REPORT_REMINDER, { deliverAs: "followUp" });
      } catch (err) {
        if (err === null) return;
      }
    } else if (action.kind === "close") {
      if (seq > 0) return;
      await submit(action.params, ctx);
    }
  });
}
