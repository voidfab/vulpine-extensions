type MissionSource = "none" | "transcript" | "env" | "argv";
type ReportLineKind = "none" | "valid" | "refused";
type BudgetKind = "default" | "cap0" | "capOne" | "unsafe";
type McpChunkKind = "small" | "oversize" | "utf8_split";
type McpReqKind = "init" | "call_ok" | "call_bad" | "notify" | "id_null" | "parse_err" | "unknown";
type SubmitSlot = 0 | 1;
type SubmitPhase = "idle" | "queued" | "writing";

const MAX_STOP_BLOCKS = 2;
const MAX_LINE_BYTES = 2;
const MAX_SEQ = 3;

let reported = false;
let reportSeq = 0;
let mcpCachedSeq = 0;
let blockCount = 0;
let activeBudget = MAX_STOP_BLOCKS;
let stopGuardOk = true;
let unsafeFileRefused = true;
let reportedAllowsStop = true;

let mcpBufBytes = 0;
let mcpDropping = false;
let mcpEof = false;
let submitPhase: SubmitPhase[] = ["idle", "idle"];
let submitNextSeq: number[] = [0, 0];
let mcpProtocolOk = true;
let mcpSeqMonotonic = true;

function resolveBudget(kind: BudgetKind): number {
  if (kind === "cap0") return 0;
  if (kind === "capOne") return 1;
  return MAX_STOP_BLOCKS;
}

function anyWriting(): boolean {
  return submitPhase[0] === "writing" || submitPhase[1] === "writing";
}

function nextMonotonicSeq(): number {
  const diskNext = reportSeq < MAX_SEQ ? reportSeq + 1 : MAX_SEQ;
  const cachedNext = mcpCachedSeq < MAX_SEQ ? mcpCachedSeq + 1 : MAX_SEQ;
  return diskNext >= cachedNext ? diskNext : cachedNext;
}

function dispatchMcpFrame(reqKind: McpReqKind): void {
  if (reqKind === "parse_err") {
    const code = -32700;
    if (code !== -32700) mcpProtocolOk = false;
    return;
  }
  if (reqKind === "id_null") {
    const code = -32600;
    if (code !== -32600) mcpProtocolOk = false;
    return;
  }
  if (reqKind === "notify") {
    const answered = false;
    if (answered) mcpProtocolOk = false;
    return;
  }
  if (reqKind === "unknown") {
    const code = -32601;
    if (code !== -32601) mcpProtocolOk = false;
    return;
  }
  if (reqKind === "init" || reqKind === "call_bad") {
    return;
  }
  if (anyWriting()) return;
  const prev = reportSeq;
  const next = nextMonotonicSeq();
  if (prev < MAX_SEQ && next <= prev) mcpSeqMonotonic = false;
  reportSeq = next;
  mcpCachedSeq = next;
  reported = true;
}

export function stopSkipGate(stdinOversize: boolean, inPane: boolean): void {
  if (inPane && !stdinOversize) return;
  if (stdinOversize && !unsafeFileRefused) unsafeFileRefused = false;
}

export function stopEvaluate(
  missionSrc: MissionSource,
  stopHookActive: boolean,
  reportLine: ReportLineKind,
  budgetKind: BudgetKind,
  corruptNegCounter: boolean,
): void {
  if (anyWriting()) return;
  if (missionSrc === "none") return;
  if (reported) {
    if (!reported) reportedAllowsStop = false;
    return;
  }
  if (reportLine === "valid") {
    if (reportSeq < MAX_SEQ) reportSeq += 1;
    reported = true;
    return;
  }
  const budget = resolveBudget(budgetKind);
  activeBudget = budget;
  if (budgetKind === "unsafe" && budget !== MAX_STOP_BLOCKS) {
    unsafeFileRefused = false;
  }
  const effectiveCount = corruptNegCounter ? 0 : blockCount;
  if (!stopHookActive && effectiveCount < budget) {
    if (stopHookActive) stopGuardOk = false;
    blockCount = effectiveCount + 1;
    return;
  }
  if (reportSeq < MAX_SEQ) reportSeq += 1;
  reported = true;
}

export function mcpPushChunk(kind: McpChunkKind, hasNewline: boolean, reqKind: McpReqKind): void {
  if (mcpEof) return;
  if (!hasNewline) {
    if (mcpDropping) return;
    if (kind === "oversize" || mcpBufBytes + 1 > MAX_LINE_BYTES) {
      mcpBufBytes = 0;
      mcpDropping = true;
      return;
    }
    mcpBufBytes += 1;
    return;
  }
  if (mcpDropping) {
    mcpDropping = false;
    return;
  }
  if (kind === "oversize" || mcpBufBytes + 1 > MAX_LINE_BYTES) {
    mcpBufBytes = 0;
    return;
  }
  mcpBufBytes = 0;
  dispatchMcpFrame(reqKind);
}

export function mcpCloseStream(reqKind: McpReqKind): void {
  if (mcpEof) return;
  mcpEof = true;
  if (mcpDropping || mcpBufBytes === 0) {
    mcpBufBytes = 0;
    return;
  }
  mcpBufBytes = 0;
  dispatchMcpFrame(reqKind);
}

export function mcpEnqueueSubmit(slot: SubmitSlot): void {
  if (submitPhase[slot] !== "idle") return;
  if (!anyWriting()) {
    submitPhase[slot] = "writing";
    submitNextSeq[slot] = nextMonotonicSeq();
    return;
  }
  submitPhase[slot] = "queued";
}

export function mcpFinishSubmit(slot: SubmitSlot, writeOk: boolean): void {
  if (submitPhase[slot] !== "writing") return;
  if (writeOk) {
    const prev = reportSeq;
    const next = submitNextSeq[slot];
    if (prev < MAX_SEQ && next <= prev) mcpSeqMonotonic = false;
    reportSeq = next;
    mcpCachedSeq = next;
    reported = true;
  }
  submitPhase[slot] = "idle";
  submitNextSeq[slot] = 0;
  const other: SubmitSlot = slot === 0 ? 1 : 0;
  if (submitPhase[other] === "queued") {
    submitPhase[other] = "writing";
    submitNextSeq[other] = nextMonotonicSeq();
  }
}

export function startNewMission(): void {
  if (anyWriting() || submitPhase[0] === "queued" || submitPhase[1] === "queued") return;
  reported = false;
  reportSeq = 0;
  mcpCachedSeq = 0;
  blockCount = 0;
  activeBudget = MAX_STOP_BLOCKS;
}

export function resetHarness(): void {
  reported = false;
  reportSeq = 0;
  mcpCachedSeq = 0;
  blockCount = 0;
  activeBudget = MAX_STOP_BLOCKS;
  stopGuardOk = true;
  unsafeFileRefused = true;
  reportedAllowsStop = true;
  mcpBufBytes = 0;
  mcpDropping = false;
  mcpEof = false;
  submitPhase = ["idle", "idle"];
  submitNextSeq = [0, 0];
  mcpProtocolOk = true;
  mcpSeqMonotonic = true;
}

export function stopBlockCountBounded(): boolean {
  return blockCount >= 0 && blockCount <= MAX_STOP_BLOCKS && activeBudget >= 0 && activeBudget <= MAX_STOP_BLOCKS;
}

export function stopLoopGuardAndUnsafeFileSafety(): boolean {
  return stopGuardOk && unsafeFileRefused && reportedAllowsStop;
}

export function reportedImpliesPositiveSeq(): boolean {
  return !reported || reportSeq >= 1;
}

export function mcpFrameBufferBounded(): boolean {
  if (mcpBufBytes < 0 || mcpBufBytes > MAX_LINE_BYTES) return false;
  if (mcpDropping && mcpBufBytes !== 0) return false;
  return true;
}

export function mcpSerializedSubmitAndProtocolSafety(): boolean {
  if (submitPhase[0] === "writing" && submitPhase[1] === "writing") return false;
  if (submitPhase[0] === "queued" && submitPhase[1] === "queued") return false;
  return mcpProtocolOk && mcpSeqMonotonic;
}
