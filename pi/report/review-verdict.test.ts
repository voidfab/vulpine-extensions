import { describe, expect, test } from "bun:test";
import { buildReport, EVIDENCE_KINDS, reviewVerdictWord, validateReportInput } from "./index.ts";

const CONTEXT = { pane_id: "wB:p1", seq: 1, at: "2026-10-12T18:00:00.000Z", cwd: "/w/t", session_path: null, mission_file: null, first_report: true };
const FINDINGS = { kind: "review-findings" as const, text: "1. a test is missing for the empty batch" };

describe("the review-verdict kind", () => {
  test("is an evidence kind whose text is ACCEPT or REVISE", () => {
    expect(EVIDENCE_KINDS).toContain("review-verdict");
    expect(reviewVerdictWord("ACCEPT")).toBe("ACCEPT");
    expect(reviewVerdictWord("VERDICT: revise")).toBe("REVISE");
    expect(reviewVerdictWord("accept, mostly")).toBeNull();
    expect(validateReportInput({ status: "done", summary: "Reviewed the batch.", evidence: [{ kind: "review-verdict", text: "LGTM" }] })).toEqual({
      ok: false,
      error: "review-verdict text must be ACCEPT or REVISE",
    });
  });
  test("the verdict parameter is enough evidence for a done review", () => {
    expect(validateReportInput({ status: "done", summary: "Reviewed the batch; nothing to change.", verdict: "ACCEPT" })).toEqual({ ok: true });
    expect(validateReportInput({ status: "done", summary: "Reviewed the batch.", verdict: "MAYBE" })).toEqual({ ok: false, error: "verdict must be ACCEPT or REVISE" });
  });
  test("two different verdicts are refused", () => {
    expect(
      validateReportInput({ status: "done", summary: "Reviewed the batch.", verdict: "ACCEPT", evidence: [{ kind: "review-verdict", text: "REVISE" }] }),
    ).toEqual({ ok: false, error: "the report gives two different verdicts; give one, ACCEPT or REVISE" });
    expect(
      validateReportInput({ status: "done", summary: "Reviewed the batch.", verdict: "REVISE", evidence: [{ kind: "review-verdict", text: "VERDICT: REVISE" }] }),
    ).toEqual({ ok: true });
  });
  test("the report carries it once: review_verdict and one leading review-verdict item", () => {
    const fromParam = buildReport({ status: "done", summary: "Reviewed the batch.", verdict: "REVISE", evidence: [FINDINGS] }, CONTEXT);
    expect(fromParam.review_verdict).toBe("REVISE");
    expect(fromParam.evidence).toEqual([{ kind: "review-verdict", text: "REVISE" }, FINDINGS]);
    const fromItem = buildReport({ status: "done", summary: "Reviewed the batch.", evidence: [FINDINGS, { kind: "review-verdict", text: "verdict: accept" }] }, CONTEXT);
    expect(fromItem.review_verdict).toBe("ACCEPT");
    expect(fromItem.evidence).toEqual([{ kind: "review-verdict", text: "ACCEPT" }, FINDINGS]);
  });
  test("a report without one keeps the shape every reader knew", () => {
    const plain = buildReport({ status: "done", summary: "Built it.", evidence: [{ kind: "tests-run", text: "bun test: 4 pass" }] }, CONTEXT);
    expect("review_verdict" in plain).toBe(false);
    expect(plain.evidence).toEqual([{ kind: "tests-run", text: "bun test: 4 pass" }]);
  });
});
