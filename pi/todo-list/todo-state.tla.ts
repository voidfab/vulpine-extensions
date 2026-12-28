type TodoStatus = "empty" | "pending" | "in_progress" | "completed";
type Slot = 0 | 1 | 2;
type SingleMutOp = "start" | "complete" | "reopen" | "remove";
type BatchStep1 = "add_root" | "add_child" | "complete" | "remove";
type BatchStep2 = "add_root" | "clear_completed" | "move_self" | "invalid";

const MAX_TODO_ITEMS = 3;
const MAX_NEXT_ID = 4;

let itemId: number[] = [0, 0, 0];
let itemStatus: TodoStatus[] = ["empty", "empty", "empty"];
let itemParent: number[] = [0, 0, 0];
let nextId = 1;
let lockHeld = false;
let diskCorrupt = false;
let rollbackViolated = false;

function findSlotById(ids: number[], id: number): number {
  if (id <= 0) return -1;
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (ids[i] === id) return i;
  }
  return -1;
}

function findEmptySlot(ids: number[]): number {
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (ids[i] === 0) return i;
  }
  return -1;
}

function compactDraft(ids: number[], statuses: TodoStatus[], parents: number[]): void {
  let write = 0;
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (ids[i] > 0) {
      if (write !== i) {
        ids[write] = ids[i];
        statuses[write] = statuses[i];
        parents[write] = parents[i];
        ids[i] = 0;
        statuses[i] = "empty";
        parents[i] = 0;
      }
      write += 1;
    }
  }
}

function isDescendant(ids: number[], parents: number[], rootId: number, candidateId: number): boolean {
  let cur = candidateId;
  for (let step = 0; step < MAX_TODO_ITEMS + 1; step += 1) {
    if (cur === rootId) return true;
    const idx = findSlotById(ids, cur);
    if (idx < 0) return false;
    cur = parents[idx];
    if (cur === 0) return false;
  }
  return false;
}

function reopenAncestors(ids: number[], statuses: TodoStatus[], parents: number[], startParentId: number): void {
  let cur = startParentId;
  for (let step = 0; step < MAX_TODO_ITEMS; step += 1) {
    const idx = findSlotById(ids, cur);
    if (idx < 0) return;
    if (statuses[idx] === "completed") statuses[idx] = "pending";
    cur = parents[idx];
    if (cur === 0) return;
  }
}

function applyAddOrClear(
  ids: number[],
  statuses: TodoStatus[],
  parents: number[],
  draftNextId: number,
  op: "add_root" | "add_child" | "clear_completed",
  parentSlot: Slot,
): number {
  if (op === "clear_completed") {
    for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
      if (ids[i] > 0 && statuses[i] === "completed") {
        ids[i] = 0;
        statuses[i] = "empty";
        parents[i] = 0;
      }
    }
    compactDraft(ids, statuses, parents);
    return draftNextId;
  }
  const free = findEmptySlot(ids);
  if (free < 0 || draftNextId > MAX_NEXT_ID) return -1;
  if (op === "add_child" && (ids[parentSlot] === 0 || statuses[parentSlot] === "completed")) return -1;
  ids[free] = draftNextId;
  statuses[free] = "pending";
  parents[free] = op === "add_child" ? ids[parentSlot] : 0;
  return draftNextId + 1;
}

function applyDeleteSubtree(ids: number[], statuses: TodoStatus[], parents: number[], targetId: number): void {
  const toRemove = [false, false, false];
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (ids[i] > 0 && isDescendant(ids, parents, targetId, ids[i])) toRemove[i] = true;
  }
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (toRemove[i]) {
      ids[i] = 0;
      statuses[i] = "empty";
      parents[i] = 0;
    }
  }
  compactDraft(ids, statuses, parents);
}

function setSubtreeStatus(ids: number[], statuses: TodoStatus[], parents: number[], targetId: number, status: TodoStatus): void {
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (ids[i] > 0 && isDescendant(ids, parents, targetId, ids[i])) statuses[i] = status;
  }
}

function applyStep(
  ids: number[],
  statuses: TodoStatus[],
  parents: number[],
  draftNextId: number,
  op: BatchStep1 | BatchStep2 | SingleMutOp | "move",
  target: Slot,
  parentSlot: Slot,
): number {
  if (op === "invalid") return -1;
  if (op === "add_root" || op === "add_child" || op === "clear_completed") {
    return applyAddOrClear(ids, statuses, parents, draftNextId, op, parentSlot);
  }
  if (ids[target] === 0) return -1;
  const targetId = ids[target];
  if (op === "start") {
    statuses[target] = "in_progress";
    reopenAncestors(ids, statuses, parents, parents[target]);
    return draftNextId;
  }
  if (op === "complete") {
    setSubtreeStatus(ids, statuses, parents, targetId, "completed");
    return draftNextId;
  }
  if (op === "reopen") {
    setSubtreeStatus(ids, statuses, parents, targetId, "pending");
    reopenAncestors(ids, statuses, parents, parents[target]);
    return draftNextId;
  }
  if (op === "move" || op === "move_self") {
    const pSlot = op === "move_self" ? target : parentSlot;
    if (ids[pSlot] === 0 || statuses[pSlot] === "completed") return -1;
    const newParentId = ids[pSlot];
    if (isDescendant(ids, parents, targetId, newParentId)) return -1;
    parents[target] = newParentId;
    return draftNextId;
  }
  applyDeleteSubtree(ids, statuses, parents, targetId);
  return draftNextId;
}

function runSingleStep(op: BatchStep1 | BatchStep2 | SingleMutOp | "move", target: Slot, parentSlot: Slot): void {
  const draftId = [itemId[0], itemId[1], itemId[2]];
  const draftStatus: TodoStatus[] = [itemStatus[0], itemStatus[1], itemStatus[2]];
  const draftParent = [itemParent[0], itemParent[1], itemParent[2]];
  const next = applyStep(draftId, draftStatus, draftParent, nextId, op, target, parentSlot);
  if (next < 0) return;
  itemId = draftId;
  itemStatus = draftStatus;
  itemParent = draftParent;
  nextId = next;
}

export function addRoot(): void {
  runSingleStep("add_root", 0, 0);
}

export function addChild(parentSlot: Slot): void {
  runSingleStep("add_child", 0, parentSlot);
}

export function mutateItem(op: SingleMutOp, target: Slot): void {
  runSingleStep(op, target, 0);
}

export function moveItem(target: Slot, parentSlot: Slot): void {
  runSingleStep("move", target, parentSlot);
}

export function clearCompletedItems(): void {
  runSingleStep("clear_completed", 0, 0);
}

export function execAtomicBatch(step1: BatchStep1, slot1: Slot, step2: BatchStep2): void {
  const snapId = [itemId[0], itemId[1], itemId[2]];
  const snapStatus: TodoStatus[] = [itemStatus[0], itemStatus[1], itemStatus[2]];
  const snapParent = [itemParent[0], itemParent[1], itemParent[2]];
  const snapNext = nextId;
  const draftId = [snapId[0], snapId[1], snapId[2]];
  const draftStatus: TodoStatus[] = [snapStatus[0], snapStatus[1], snapStatus[2]];
  const draftParent = [snapParent[0], snapParent[1], snapParent[2]];

  const after1 = applyStep(draftId, draftStatus, draftParent, nextId, step1, slot1, slot1);
  if (after1 < 0) {
    if (nextId !== snapNext || itemId[0] !== snapId[0] || itemId[1] !== snapId[1] || itemId[2] !== snapId[2]) {
      rollbackViolated = true;
    }
    return;
  }

  const after2 = applyStep(draftId, draftStatus, draftParent, after1, step2, slot1, slot1);
  if (after2 < 0) {
    if (nextId !== snapNext || itemStatus[0] !== snapStatus[0] || itemParent[0] !== snapParent[0]) {
      rollbackViolated = true;
    }
    return;
  }

  itemId = draftId;
  itemStatus = draftStatus;
  itemParent = draftParent;
  nextId = after2;
}

export function execBatchOverflow(): void {
  if (nextId < 1) rollbackViolated = true;
}

export function mutateFile(validMutation: boolean, throwsError: boolean): void {
  lockHeld = true;
  if (!throwsError && validMutation) {
    diskCorrupt = false;
  }
  lockHeld = false;
}

export function resetTodoModel(): void {
  itemId = [0, 0, 0];
  itemStatus = ["empty", "empty", "empty"];
  itemParent = [0, 0, 0];
  nextId = 1;
  lockHeld = false;
  diskCorrupt = false;
  rollbackViolated = false;
}

export function itemCountAndIdsValid(): boolean {
  if (nextId < 1 || nextId > MAX_NEXT_ID + 1) return false;
  let count = 0;
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (itemId[i] === 0) {
      if (itemStatus[i] !== "empty" || itemParent[i] !== 0) return false;
      continue;
    }
    count += 1;
    if (itemId[i] < 1 || itemId[i] >= nextId) return false;
    if (itemStatus[i] === "empty") return false;
    for (let j = i + 1; j < MAX_TODO_ITEMS; j += 1) {
      if (itemId[j] === itemId[i]) return false;
    }
  }
  return count <= MAX_TODO_ITEMS;
}

export function hierarchyAcyclicAndValid(): boolean {
  for (let i = 0; i < MAX_TODO_ITEMS; i += 1) {
    if (itemId[i] === 0) continue;
    const pid = itemParent[i];
    if (pid === 0) continue;
    const pIdx = findSlotById(itemId, pid);
    if (pIdx < 0 || pIdx === i) return false;
    if (itemStatus[pIdx] === "completed" && itemStatus[i] !== "completed") return false;

    let cur = pid;
    let reachedRoot = false;
    for (let step = 0; step < MAX_TODO_ITEMS; step += 1) {
      const idx = findSlotById(itemId, cur);
      if (idx < 0) return false;
      if (itemParent[idx] === 0) {
        reachedRoot = true;
        break;
      }
      cur = itemParent[idx];
    }
    if (!reachedRoot) return false;
  }
  return true;
}

export function atomicRollbackAndLockSafety(): boolean {
  return !rollbackViolated && !diskCorrupt && !lockHeld;
}
