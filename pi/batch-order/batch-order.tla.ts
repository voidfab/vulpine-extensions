type SlotId = 0 | 1;
type ToolKind = "read" | "write" | "bash";
type FileTarget = "A" | "B";
type CallPhase = "idle" | "queued" | "waiting" | "running" | "done" | "aborted";

let phases: CallPhase[] = ["idle", "idle"];
let kinds: ToolKind[] = ["read", "read"];
let targets: FileTarget[] = ["A", "A"];
let active: boolean[] = [false, false];
let depGen: number[] = [0, 0];
let depResolved: boolean[] = [false, false];
let depCancelled: boolean[] = [false, false];
let deps0Gen: number[] = [-1, -1];
let deps1Gen: number[] = [-1, -1];

function getDeps(id: SlotId): number[] {
  return id === 0 ? deps0Gen : deps1Gen;
}

function setDeps(id: SlotId, next: number[]): void {
  if (id === 0) deps0Gen = next;
  else deps1Gen = next;
}

function conflictsWith(
  earlierKind: ToolKind,
  earlierTarget: FileTarget,
  laterKind: ToolKind,
  laterTarget: FileTarget,
): boolean {
  if (earlierKind === "bash") return true;
  if (laterKind === "bash") return earlierKind === "write";
  if (earlierTarget !== laterTarget) return false;
  return !(earlierKind === "read" && laterKind === "read");
}

function releaseSlot(id: SlotId, cancel: boolean): void {
  if (!active[id]) return;
  active[id] = false;
  if (cancel) depCancelled[id] = true;
  depResolved[id] = true;
}

export function onToolCall(id: SlotId, kind: ToolKind, target: FileTarget): void {
  if (active[id]) return;
  if (phases[id] !== "idle") return;
  const nextDeps = [-1, -1];
  for (let j = 0; j < 2; j += 1) {
    if (active[j] && conflictsWith(kinds[j], targets[j], kind, target)) {
      nextDeps[j] = depGen[j];
    }
  }
  kinds[id] = kind;
  targets[id] = target;
  setDeps(id, nextDeps);
  active[id] = true;
  depGen[id] = 0;
  depResolved[id] = false;
  depCancelled[id] = false;
  phases[id] = "queued";
}

export function startExecute(id: SlotId): void {
  if (phases[id] !== "queued") return;
  phases[id] = "waiting";
}

export function enterToolBody(id: SlotId): void {
  if (phases[id] !== "waiting") return;
  const d = getDeps(id);
  let anyCancelled = depCancelled[id];
  for (let j = 0; j < 2; j += 1) {
    if (d[j] < 0) continue;
    if (d[j] < depGen[j]) {
      anyCancelled = true;
    } else {
      if (!depResolved[j]) return;
      if (depCancelled[j]) anyCancelled = true;
    }
  }
  if (anyCancelled) {
    phases[id] = "aborted";
    releaseSlot(id, false);
    return;
  }
  phases[id] = "running";
}

export function abortWaiting(id: SlotId): void {
  if (phases[id] !== "waiting") return;
  phases[id] = "aborted";
  releaseSlot(id, false);
}

export function finishRunning(id: SlotId): void {
  if (phases[id] !== "running") return;
  phases[id] = "done";
  releaseSlot(id, false);
}

export function releaseAll(): void {
  for (let j = 0; j < 2; j += 1) {
    if (!active[j]) continue;
    if (phases[j] === "running") {
      if (depGen[j] < 1) {
        depGen[j] = 1;
        depResolved[j] = false;
        depCancelled[j] = false;
      }
    } else {
      active[j] = false;
      depCancelled[j] = true;
      depResolved[j] = true;
    }
  }
}

export function resetQueue(): void {
  for (let j = 0; j < 2; j += 1) {
    if (phases[j] === "queued" || phases[j] === "waiting" || phases[j] === "running") return;
  }
  phases = ["idle", "idle"];
  kinds = ["read", "read"];
  targets = ["A", "A"];
  active = [false, false];
  depGen = [0, 0];
  depResolved = [false, false];
  depCancelled = [false, false];
  deps0Gen = [-1, -1];
  deps1Gen = [-1, -1];
}

export function noDependencyOverlap(): boolean {
  for (let i = 0; i < 2; i += 1) {
    if (phases[i] !== "running") continue;
    const d = getDeps(i === 0 ? 0 : 1);
    for (let j = 0; j < 2; j += 1) {
      if (d[j] >= 0 && (phases[j] === "queued" || phases[j] === "waiting" || phases[j] === "running")) {
        return false;
      }
    }
  }
  return true;
}

export function noConflictingConcurrentRuns(): boolean {
  if (phases[0] !== "running" || phases[1] !== "running") return true;
  const k0 = kinds[0];
  const k1 = kinds[1];
  if (k0 === "bash" && k1 === "bash") return false;
  if ((k0 === "write" && k1 === "bash") || (k0 === "bash" && k1 === "write")) return false;
  if (targets[0] === targets[1] && ((k0 === "write" && k1 === "write") || (k0 === "write" && k1 === "read") || (k0 === "read" && k1 === "write"))) {
    return false;
  }
  return true;
}

export function terminalCallsReleased(): boolean {
  for (let i = 0; i < 2; i += 1) {
    if ((phases[i] === "done" || phases[i] === "aborted") && (active[i] || !depResolved[i])) {
      return false;
    }
  }
  return true;
}
