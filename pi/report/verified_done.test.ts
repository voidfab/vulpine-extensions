import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import {
  buildRunEvidence,
  CHECK_COMMAND,
  checkSummary,
  classifyToolResult,
  RunEvidenceSchema,
  VerifiedDoneService,
  verifiedDoneLive,
} from "./verified_done.ts";

describe("classifyToolResult & CHECK_COMMAND", () => {
  test("classifies all 5 tool evidence kinds cleanly", () => {
    expect(classifyToolResult({ toolName: "read", input: { path: "src/a.ts" } })).toBe("read");
    expect(classifyToolResult({ toolName: "bash", input: { command: "git status" } })).toBe("read");
    expect(classifyToolResult({ toolName: "edit", input: { path: "src/a.ts" } })).toBe("mutation");
    expect(classifyToolResult({ toolName: "write", input: { path: "src/b.ts" } })).toBe("mutation");
    expect(classifyToolResult({ toolName: "bash", input: { command: "echo ok > out.txt" } })).toBe("mutation");
    expect(classifyToolResult({ toolName: "bash", input: { command: "bun test" }, exitCode: 0 })).toBe("check-pass");
    expect(classifyToolResult({ toolName: "bash", input: { command: "cargo clippy" }, exitCode: 1 })).toBe("check-fail");
    expect(classifyToolResult({ toolName: "custom_noop", input: {} })).toBe("unknown");
  });

  test("CHECK_COMMAND recognizes required test, lint, typecheck, and build tools", () => {
    for (const cmd of [
      "npm test",
      "pnpm lint",
      "bun typecheck",
      "pytest -q",
      "jest",
      "vitest run",
      "tsc --noEmit",
      "eslint .",
      "ruff check .",
      "cargo test",
      "cargo check",
      "cargo build",
      "cargo clippy",
      "go test ./...",
      "go vet ./...",
      "make test",
      "swift test",
      "xcodebuild test -scheme App",
    ]) {
      expect(CHECK_COMMAND.test(cmd)).toBe(true);
    }
  });
});

describe("checkSummary & fail-closed ambiguous exit codes", () => {
  test("parses runner summaries for node:test, bun test, pytest, cargo test, tsc, ruff, and clippy", () => {
    expect(checkSummary("ℹ tests 4\nℹ pass 4\nℹ fail 0")).toBe("pass");
    expect(checkSummary("ℹ tests 4\nℹ pass 3\nℹ fail 1")).toBe("fail");
    expect(checkSummary(" 5 pass\n 0 fail")).toBe("pass");
    expect(checkSummary("5 pass / 2 fail")).toBe("fail");
    expect(checkSummary("===== 7 passed in 0.14s =====")).toBe("pass");
    expect(checkSummary("===== 1 failed, 6 passed in 0.21s =====")).toBe("fail");
    expect(checkSummary("test result: ok. 8 passed; 0 failed; 0 ignored")).toBe("pass");
    expect(checkSummary("test result: FAILED. 7 passed; 1 failed; 0 ignored")).toBe("fail");
    expect(checkSummary("src/app.ts(10,5): error TS2322: Type 'string' is not assignable to type 'number'.")).toBe("fail");
    expect(checkSummary("src/app.py:12:5: F401 'os' imported but unused\nFound 1 error.")).toBe("fail");
    expect(checkSummary("error[E0308]: mismatched types\n  --> src/lib.rs:4:5")).toBe("fail");
  });

  test("parsed failure overrides ambiguous or zero exit code fail-closed to check-fail", () => {
    expect(classifyToolResult({ toolName: "bash", command: "bun test", exitCode: null, outputTail: "3 pass\n1 fail" })).toBe("check-fail");
    expect(classifyToolResult({ toolName: "bash", command: "tsc --noEmit", exitCode: 0, outputTail: "error TS2304: Cannot find name 'x'." })).toBe("check-fail");
    expect(classifyToolResult({ toolName: "bash", command: "cargo test", exitCode: null })).toBe("check-fail");
  });
});

describe("buildRunEvidence & VerifiedDoneService", () => {
  test("invalidates verified_done when a mutation occurs after the last check-pass", () => {
    const evidence = buildRunEvidence([
      { toolName: "read", input: { path: "a.ts" } },
      { toolName: "edit", input: { path: "a.ts" } },
      { toolName: "bash", command: "bun test", exitCode: 0, outputTail: " 3 pass\n 0 fail" },
      { toolName: "write", input: { path: "b.ts" } },
    ]);
    expect(evidence.reads).toBe(1);
    expect(evidence.mutations).toBe(2);
    expect(evidence.checks_passed).toBe(1);
    expect(evidence.checks_failed).toBe(0);
    expect(evidence.unverified_mutations_after_last_check).toBe(1);
    expect(evidence.verified_done).toBe(false);
    expect(evidence.judge_mode).toBe("annotate_only");
    expect(evidence.check_summaries).toEqual([{ command: "bun test", kind: "check-pass", summary: "3 pass / 0 fail" }]);
  });

  test("marks verified_done true on clean check-after-mutation with deterministic sha256 and Effect service", async () => {
    const events = [
      { toolName: "edit", input: { path: "a.ts" } },
      { toolName: "bash", command: "pytest", exitCode: 1, outputTail: "=== 1 failed in 0.12s ===" },
      { toolName: "edit", input: { path: "a.ts" } },
      { toolName: "bash", command: "pytest", exitCode: 0, outputTail: "=== 4 passed in 0.11s ===" },
    ];
    const a = buildRunEvidence(events);
    const b = await Effect.runPromise(
      Effect.gen(function* () {
        const svc = yield* VerifiedDoneService;
        return yield* svc.buildRunEvidence(events);
      }).pipe(Effect.provide(verifiedDoneLive)),
    );
    expect(a.verified_done).toBe(true);
    expect(a.unverified_mutations_after_last_check).toBe(0);
    expect(a.checks_passed).toBe(1);
    expect(a.checks_failed).toBe(1);
    expect(a.judge_mode).toBe("annotate_only");
    expect(a.evidence_sha256).toMatch(/^[0-9a-f]{64}$/);
    expect(b).toEqual(a);
    expect(Schema.decodeUnknownSync(RunEvidenceSchema)(a)).toEqual(a);
  });
});
