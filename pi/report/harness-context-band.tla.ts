type FileReadKind = "regular_ok" | "symlink" | "non_regular" | "oversized" | "nul_byte";
type BandLevel = 0 | 55 | 70 | 85;
type HarnessName = "claude" | "codex";
type TurnOutcomeKind = "succeeded" | "truncated" | "failed_net" | "failed_hard" | "canceled";
type StampKind = "none" | "remind" | "resume" | "close";
type ReminderBudget = 0 | 1 | 2;
type ResumeBudget = 0 | 1;

const MAX_TURN = 3;
const MAX_EPOCH_ADVISORIES = 3;

let unsafeReadAccepted = false;

let bandLevel: BandLevel = 0;
let pendingBand: BandLevel = 0;
let priorBand: BandLevel = 0;
let advisoryFiresInEpoch = 0;
let bandViolation = false;

let reported = false;
let closed = false;
let reminders = 0;
let resumes = 0;
let maxReminders: ReminderBudget = 1;
let maxResumes: ResumeBudget = 1;
let turn = 0;
let stampPending: StampKind = "none";
let stampAtTurn = 0;
let closeCount = 0;
let settleViolation = false;

export function harnessReadOptional(kind: FileReadKind): void {
  const accepted = kind === "regular_ok";
  if (kind !== "regular_ok" && accepted) {
    unsafeReadAccepted = true;
  }
}

export function cbAssistantUsage(band: BandLevel, isSidechain: boolean): void {
  if (isSidechain) return;
  bandLevel = band;
  pendingBand = band;
}

export function cbUserEvent(isGenuinePrompt: boolean): void {
  if (!isGenuinePrompt || pendingBand === 0) return;
  if (pendingBand > priorBand) priorBand = pendingBand;
  pendingBand = 0;
}

export function cbEvaluateStop(
  harness: HarnessName,
  asContext: boolean,
  stopHookActive: boolean,
  enabledFlag: boolean,
): void {
  if (!enabledFlag || stopHookActive) return;
  if (harness === "codex" && asContext) return;
  if (bandLevel === 0 || bandLevel <= priorBand) return;
  if (bandLevel <= priorBand) bandViolation = true;
  priorBand = bandLevel;
  advisoryFiresInEpoch += 1;
}

export function cbCompaction(): void {
  bandLevel = 0;
  pendingBand = 0;
  priorBand = 0;
  advisoryFiresInEpoch = 0;
}

export function missionConfigureBudgets(remBudget: ReminderBudget, resBudget: ResumeBudget): void {
  if (turn !== 0 || reported || closed || stampPending !== "none" || reminders !== 0 || resumes !== 0) return;
  maxReminders = remBudget;
  maxResumes = resBudget;
}

export function missionStartTurn(): void {
  if (turn < MAX_TURN) turn += 1;
}

export function missionSubmitReport(): void {
  reported = true;
}

export function missionBeginSettle(outcome: TurnOutcomeKind, negativeCounterInput: boolean): void {
  if (reported || closed || stampPending !== "none") return;
  const effReminders = negativeCounterInput ? 0 : reminders;
  const effResumes = negativeCounterInput ? 0 : resumes;
  if (effReminders < 0 || effResumes < 0) settleViolation = true;

  if (outcome === "failed_hard") {
    closed = true;
    stampPending = "close";
    stampAtTurn = turn;
    return;
  }
  if (outcome === "failed_net") {
    if (resumes < maxResumes) {
      resumes += 1;
      stampPending = "resume";
      stampAtTurn = turn;
      return;
    }
    closed = true;
    stampPending = "close";
    stampAtTurn = turn;
    return;
  }
  if (outcome === "succeeded" || outcome === "truncated") {
    if (reminders < maxReminders) {
      reminders += 1;
      stampPending = "remind";
      stampAtTurn = turn;
      return;
    }
    closed = true;
    stampPending = "close";
    stampAtTurn = turn;
  }
}

export function missionFinishStamp(): void {
  if (stampPending === "none") return;
  const action = stampPending;
  stampPending = "none";
  if (action === "close") {
    if (reported) return;
    closeCount += 1;
    if (closeCount > 1) settleViolation = true;
    return;
  }
  if (turn !== stampAtTurn || closed || reported) return;
  if (action === "remind" && reminders > maxReminders) settleViolation = true;
  if (action === "resume" && resumes > maxResumes) settleViolation = true;
}

export function resetModel(): void {
  unsafeReadAccepted = false;
  bandLevel = 0;
  pendingBand = 0;
  priorBand = 0;
  advisoryFiresInEpoch = 0;
  bandViolation = false;
  reported = false;
  closed = false;
  reminders = 0;
  resumes = 0;
  maxReminders = 1;
  maxResumes = 1;
  turn = 0;
  stampPending = "none";
  stampAtTurn = 0;
  closeCount = 0;
  settleViolation = false;
}

export function harnessUnsafeReadsRefused(): boolean {
  return !unsafeReadAccepted;
}

export function contextBandMonotonicAndBounded(): boolean {
  if (bandViolation) return false;
  if (advisoryFiresInEpoch < 0 || advisoryFiresInEpoch > MAX_EPOCH_ADVISORIES) return false;
  if (advisoryFiresInEpoch > 0 && priorBand === 0) return false;
  return true;
}

export function settleBudgetsBounded(): boolean {
  if (settleViolation) return false;
  if (reminders < 0 || reminders > maxReminders) return false;
  if (resumes < 0 || resumes > maxResumes) return false;
  return true;
}

export function singleTerminalClosure(): boolean {
  return closeCount >= 0 && closeCount <= 1;
}
