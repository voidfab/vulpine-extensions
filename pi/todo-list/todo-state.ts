// The state machine of @fitchmultz/pi-todo-list 0.6.1 (MIT, see LICENSE), rewritten on Effect behind the same
// synchronous API.

import * as Cause from "effect/Cause";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";

export type TodoStatus = "pending" | "in_progress" | "completed";

export interface TodoItem {
  id: number;
  text: string;
  status: TodoStatus;
  parentId?: number;
}

export interface TodoState {
  items: TodoItem[];
  nextId: number;
}

export const TODO_MUTATIONS = [
  "add",
  "update",
  "move",
  "start",
  "pause",
  "complete",
  "reopen",
  "remove",
  "clear_completed",
] as const;
export type TodoMutationAction = (typeof TODO_MUTATIONS)[number];
export interface TodoMutation {
  action: TodoMutationAction;
  id?: number;
  text?: string;
  parentId?: number;
}

export const TodoStatusSchema = Schema.Literals(["pending", "in_progress", "completed"] as const);
export const TodoMutationActionSchema = Schema.Literals(TODO_MUTATIONS);
export const TodoIdSchema = Schema.Number.check(Schema.makeFilter((n) => Number.isSafeInteger(n) && n >= 1));

const decodeTodoStatus = Schema.decodeUnknownResult(TodoStatusSchema);
const decodeTodoAction = Schema.decodeUnknownResult(TodoMutationActionSchema);
const decodeTodoId = Schema.decodeUnknownResult(TodoIdSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodeBoolean = Schema.decodeUnknownResult(Schema.Boolean);

export type TodoStateErrorCode =
  | "invalid_state"
  | "invalid_item"
  | "invalid_id"
  | "invalid_text"
  | "not_found"
  | "limit_exceeded"
  | "invalid_hierarchy"
  | "invalid_operation"
  | "batch_failed";

export class TodoStateError extends Data.TaggedError("TodoStateError")<{
  readonly code: TodoStateErrorCode;
  readonly message: string;
}> {}

const stateFail = (code: TodoStateErrorCode, message: string): Effect.Effect<never, TodoStateError> =>
  Effect.fail(new TodoStateError({ code, message }));

export function unwrapTodoExit<A, E extends { readonly message: string }>(exit: Exit.Exit<A, E>): A {
  return Exit.match(exit, {
    onSuccess: (value) => value,
    onFailure: (cause) => {
      throw Option.match(Cause.findErrorOption(cause), {
        onSome: (err) => new Error(err.message),
        onNone: () => Cause.squash(cause),
      });
    },
  });
}

function runTodoStateSync<A>(effect: Effect.Effect<A, TodoStateError>): A {
  return unwrapTodoExit(Effect.runSyncExit(effect));
}

const ANSI_ESCAPE = new RegExp(`${String.fromCharCode(0x1b)}(?:\\][^${String.fromCharCode(0x07)}${String.fromCharCode(0x1b)}]*(?:${String.fromCharCode(0x07)}|${String.fromCharCode(0x1b)}\\\\)|\\[[0-?]*[ -/]*[@-~]|[@-Z\\\\-_])`, "g");
const CONTROL_CHARACTERS = /(?:\p{Cc}|\p{Bidi_Control})+/gu;
const CONTEXT_ITEMS_PER_STATUS = 25;
const CONTEXT_TEXT_LENGTH = 160;
export const LIST_PAGE_LIMIT = 100;
export const TODO_TEXT_LIMIT = 240;
export const MAX_TODO_ITEMS = 2_000;
export const MAX_BATCH_OPERATIONS = 100;
const MAX_RENDER_DEPTH = 12;

export const emptyState = (): TodoState => ({ items: [], nextId: 1 });

function ownProp(obj: object, key: string): unknown {
  return Object.hasOwn(obj, key) ? Reflect.get(obj, key) : undefined;
}

function isPlainRecord(value: unknown): value is object {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function conciseEffect(text: unknown): Effect.Effect<string, TodoStateError> {
  const decoded = decodeString(text);
  if (Result.isFailure(decoded)) return stateFail("invalid_text", "Todo text must be a string");
  const value = decoded.success.replace(ANSI_ESCAPE, " ").replace(CONTROL_CHARACTERS, " ").trim();
  if (!value) return stateFail("invalid_text", "Todo text cannot be empty");
  if ([...value].length > TODO_TEXT_LIMIT) {
    return stateFail("invalid_text", `Todo text cannot exceed ${TODO_TEXT_LIMIT} characters`);
  }
  return Effect.succeed(value);
}

function parseItemStatusEffect(value: object, id: number): Effect.Effect<TodoStatus, TodoStateError> {
  const hasStatus = Object.hasOwn(value, "status");
  const hasDone = Object.hasOwn(value, "done");
  if (hasStatus === hasDone) return stateFail("invalid_item", `Todo #${id} must have exactly one status field`);
  if (hasStatus) {
    const decoded = decodeTodoStatus(Reflect.get(value, "status"));
    return Result.isSuccess(decoded)
      ? Effect.succeed(decoded.success)
      : stateFail("invalid_item", `Invalid status for todo #${id}`);
  }
  const decodedDone = decodeBoolean(Reflect.get(value, "done"));
  if (Result.isFailure(decodedDone)) return stateFail("invalid_item", `Invalid done flag for todo #${id}`);
  return Effect.succeed(decodedDone.success ? "completed" : "pending");
}

function parseCloneItemEffect(value: unknown, ids: Set<number>): Effect.Effect<TodoItem, TodoStateError> {
  return Effect.gen(function* () {
    if (!isPlainRecord(value)) return yield* stateFail("invalid_item", "Invalid todo item");
    const rawId = ownProp(value, "id");
    const decodedId = decodeTodoId(rawId);
    if (!Result.isSuccess(decodedId) || ids.has(decodedId.success)) {
      return yield* stateFail("invalid_id", `Invalid or duplicate todo id: ${String(rawId)}`);
    }
    const id = decodedId.success;
    const rawText = decodeString(ownProp(value, "text"));
    if (Result.isFailure(rawText)) return yield* stateFail("invalid_text", `Invalid text for todo #${id}`);
    const text = yield* conciseEffect(rawText.success);
    const rawParentId = ownProp(value, "parentId");
    let parentId: number | undefined;
    if (rawParentId !== undefined) {
      const decodedParent = decodeTodoId(rawParentId);
      if (!Result.isSuccess(decodedParent)) return yield* stateFail("invalid_hierarchy", `Invalid parent for todo #${id}`);
      parentId = decodedParent.success;
    }
    const status = yield* parseItemStatusEffect(value, id);
    ids.add(id);
    return { id, text, status, ...(parentId === undefined ? {} : { parentId }) };
  });
}

function validateParentsEffect(items: readonly TodoItem[], byId: Map<number, TodoItem>): Effect.Effect<void, TodoStateError> {
  for (const todo of items) {
    if (todo.parentId === undefined) continue;
    const parent = byId.get(todo.parentId);
    if (!parent) return stateFail("invalid_hierarchy", `Todo #${todo.id} has missing parent #${todo.parentId}`);
    if (parent.status === "completed" && todo.status !== "completed") {
      return stateFail("invalid_hierarchy", `Todo #${todo.id} is open under completed parent #${parent.id}`);
    }
  }
  return Effect.void;
}

function validateCyclesEffect(items: readonly TodoItem[], byId: Map<number, TodoItem>): Effect.Effect<void, TodoStateError> {
  const resolved = new Set<number>();
  for (const todo of items) {
    const path = new Set<number>();
    let current: TodoItem | undefined = todo;
    while (current && !resolved.has(current.id)) {
      if (path.has(current.id)) return stateFail("invalid_hierarchy", `Todo hierarchy contains a cycle at #${current.id}`);
      path.add(current.id);
      current = current.parentId === undefined ? undefined : byId.get(current.parentId);
    }
    for (const id of path) resolved.add(id);
  }
  return Effect.void;
}

export function cloneStateEffect(state: unknown): Effect.Effect<TodoState, TodoStateError> {
  return Effect.gen(function* () {
    if (!isPlainRecord(state)) return yield* stateFail("invalid_state", "Invalid todo state");
    const rawItems = ownProp(state, "items");
    if (!Array.isArray(rawItems)) return yield* stateFail("invalid_state", "Invalid todo state");
    if (rawItems.length > MAX_TODO_ITEMS) {
      return yield* stateFail("limit_exceeded", `Todo item limit exceeded (${MAX_TODO_ITEMS})`);
    }
    const ids = new Set<number>();
    const items: TodoItem[] = [];
    for (const value of rawItems) items.push(yield* parseCloneItemEffect(value, ids));
    const byId = new Map(items.map((todo) => [todo.id, todo]));
    yield* validateParentsEffect(items, byId);
    yield* validateCyclesEffect(items, byId);
    const maxId = items.reduce((max, todo) => Math.max(max, todo.id), 0);
    if (maxId === Number.MAX_SAFE_INTEGER) return yield* stateFail("limit_exceeded", "Todo id limit reached");
    const decodedNext = decodeTodoId(ownProp(state, "nextId"));
    const requestedNextId = Result.isSuccess(decodedNext) ? decodedNext.success : 1;
    return { items, nextId: Math.max(requestedNextId, maxId + 1) };
  });
}

export function cloneState(state: TodoState): TodoState {
  return runTodoStateSync(cloneStateEffect(state));
}

function findItemEffect(state: TodoState, id: unknown): Effect.Effect<TodoItem, TodoStateError> {
  const decoded = decodeTodoId(id);
  if (!Result.isSuccess(decoded)) return stateFail("invalid_id", `Invalid todo id: ${String(id)}`);
  const found = state.items.find((candidate) => candidate.id === decoded.success);
  if (!found) return stateFail("not_found", `Todo #${decoded.success} not found`);
  return Effect.succeed(found);
}

function descendants(state: TodoState, id: number): Set<number> {
  const byParent = new Map<number, number[]>();
  for (const candidate of state.items) {
    if (candidate.parentId === undefined) continue;
    const children = byParent.get(candidate.parentId) ?? [];
    children.push(candidate.id);
    byParent.set(candidate.parentId, children);
  }
  const ids = new Set<number>();
  const stack = [id];
  while (stack.length > 0) {
    const current = stack.pop()!;
    if (ids.has(current)) continue;
    ids.add(current);
    for (const child of byParent.get(current) ?? []) stack.push(child);
  }
  return ids;
}

function ancestorChainEffect(state: TodoState, target: TodoItem): Effect.Effect<TodoItem[], TodoStateError> {
  if (target.parentId === undefined) return Effect.succeed([]);
  const byId = new Map(state.items.map((todo) => [todo.id, todo]));
  const seen = new Set([target.id]);
  const ancestors: TodoItem[] = [];
  let parentId: number | undefined = target.parentId;
  while (parentId !== undefined) {
    if (seen.has(parentId)) return stateFail("invalid_hierarchy", `Todo hierarchy contains a cycle at #${parentId}`);
    seen.add(parentId);
    const parent = byId.get(parentId);
    if (!parent) return stateFail("invalid_hierarchy", `Todo #${target.id} has missing parent #${parentId}`);
    ancestors.push(parent);
    parentId = parent.parentId;
  }
  return Effect.succeed(ancestors);
}

function reopenCompleted(ancestors: TodoItem[]): void {
  for (const ancestor of ancestors) if (ancestor.status === "completed") ancestor.status = "pending";
}

function addTodoEffect(state: TodoState, text: string, parentId?: unknown): Effect.Effect<TodoItem, TodoStateError> {
  return Effect.gen(function* () {
    if (state.items.length >= MAX_TODO_ITEMS) {
      return yield* stateFail("limit_exceeded", `Todo item limit reached (${MAX_TODO_ITEMS})`);
    }
    const value = yield* conciseEffect(text);
    let resolvedParentId: number | undefined;
    if (parentId !== undefined) {
      const parent = yield* findItemEffect(state, parentId);
      if (parent.status === "completed") return yield* stateFail("invalid_hierarchy", "Cannot add under a completed todo");
      resolvedParentId = parent.id;
    }
    const maxId = state.items.reduce((max, todo) => Math.max(max, todo.id), 0);
    if (maxId >= Number.MAX_SAFE_INTEGER) {
      return yield* stateFail("limit_exceeded", "Todo id limit reached");
    }
    const decodedNext = decodeTodoId(state.nextId);
    if (!Result.isSuccess(decodedNext)) {
      return yield* stateFail("limit_exceeded", "Todo id limit reached");
    }
    const allocatedId = Math.max(decodedNext.success, maxId + 1);
    if (allocatedId >= Number.MAX_SAFE_INTEGER) {
      return yield* stateFail("limit_exceeded", "Todo id limit reached");
    }
    state.nextId = allocatedId + 1;
    const added: TodoItem = {
      id: allocatedId,
      text: value,
      status: "pending",
      ...(resolvedParentId === undefined ? {} : { parentId: resolvedParentId }),
    };
    state.items.push(added);
    return added;
  });
}

function updateTodoEffect(state: TodoState, id: number, text: string): Effect.Effect<TodoItem, TodoStateError> {
  return Effect.gen(function* () {
    const found = yield* findItemEffect(state, id);
    found.text = yield* conciseEffect(text);
    return found;
  });
}

function moveTodoEffect(state: TodoState, id: number, parentId?: unknown): Effect.Effect<TodoItem, TodoStateError> {
  return Effect.gen(function* () {
    const found = yield* findItemEffect(state, id);
    if (parentId !== undefined) {
      const parent = yield* findItemEffect(state, parentId);
      if (descendants(state, id).has(parent.id)) {
        return yield* stateFail("invalid_hierarchy", "Cannot move a todo under itself or its descendant");
      }
      if (parent.status === "completed") return yield* stateFail("invalid_hierarchy", "Cannot move under a completed todo");
      found.parentId = parent.id;
    } else {
      delete found.parentId;
    }
    return found;
  });
}

function setStatusWithAncestorsEffect(state: TodoState, id: number, status: "in_progress" | "pending"): Effect.Effect<TodoItem, TodoStateError> {
  return Effect.gen(function* () {
    const target = yield* findItemEffect(state, id);
    const ancestors = yield* ancestorChainEffect(state, target);
    target.status = status;
    reopenCompleted(ancestors);
    return target;
  });
}

function completeTodoEffect(state: TodoState, id: number): Effect.Effect<number, TodoStateError> {
  return Effect.map(findItemEffect(state, id), (target) => {
    const ids = descendants(state, target.id);
    for (const candidate of state.items) if (ids.has(candidate.id)) candidate.status = "completed";
    return ids.size;
  });
}

function reopenTodoEffect(state: TodoState, id: number): Effect.Effect<number, TodoStateError> {
  return Effect.gen(function* () {
    const target = yield* findItemEffect(state, id);
    const ids = descendants(state, target.id);
    const ancestors = yield* ancestorChainEffect(state, target);
    for (const candidate of state.items) if (ids.has(candidate.id)) candidate.status = "pending";
    reopenCompleted(ancestors);
    return ids.size;
  });
}

function removeTodoEffect(state: TodoState, id: number): Effect.Effect<number, TodoStateError> {
  return Effect.map(findItemEffect(state, id), (target) => {
    const ids = descendants(state, target.id);
    state.items = state.items.filter((candidate) => !ids.has(candidate.id));
    return ids.size;
  });
}

export const addTodo = (state: TodoState, text: string, parentId?: number): TodoItem =>
  runTodoStateSync(addTodoEffect(state, text, parentId));
export const updateTodo = (state: TodoState, id: number, text: string): TodoItem =>
  runTodoStateSync(updateTodoEffect(state, id, text));
export const moveTodo = (state: TodoState, id: number, parentId?: number): TodoItem =>
  runTodoStateSync(moveTodoEffect(state, id, parentId));
export const startTodo = (state: TodoState, id: number): TodoItem =>
  runTodoStateSync(setStatusWithAncestorsEffect(state, id, "in_progress"));
export const pauseTodo = (state: TodoState, id: number): TodoItem =>
  runTodoStateSync(setStatusWithAncestorsEffect(state, id, "pending"));
export const completeTodo = (state: TodoState, id: number): number =>
  runTodoStateSync(completeTodoEffect(state, id));
export const reopenTodo = (state: TodoState, id: number): number =>
  runTodoStateSync(reopenTodoEffect(state, id));
export const removeTodo = (state: TodoState, id: number): number =>
  runTodoStateSync(removeTodoEffect(state, id));

export function clearCompleted(state: TodoState): number {
  const before = state.items.length;
  state.items = state.items.filter((candidate) => candidate.status !== "completed");
  return before - state.items.length;
}

function requiredIdEffect(operation: object): Effect.Effect<number, TodoStateError> {
  const id = ownProp(operation, "id");
  if (id === undefined) return stateFail("invalid_id", "id is required for this action");
  const decoded = decodeTodoId(id);
  return Result.isSuccess(decoded) ? Effect.succeed(decoded.success) : stateFail("invalid_id", `Invalid todo id: ${String(id)}`);
}

function requiredTextEffect(operation: object): Effect.Effect<string, TodoStateError> {
  const text = ownProp(operation, "text");
  if (text === undefined) return stateFail("invalid_text", "text is required for this action");
  const decoded = decodeString(text);
  return Result.isSuccess(decoded) ? Effect.succeed(decoded.success) : stateFail("invalid_text", "text must be a string");
}

const pluralNested = (count: number): string => (count > 1 ? ` and ${count - 1} nested item(s)` : "");

function formatClearCompleted(state: TodoState): string {
  const removed = state.items.filter((todo) => todo.status === "completed").sort((a, b) => a.id - b.id);
  const receipt = removed.map((todo) => `x #${todo.id}${todo.parentId === undefined ? "" : ` (under #${todo.parentId})`}: ${todo.text}`);
  return [`Removed ${clearCompleted(state)} completed item(s)`, ...receipt].join("\n");
}

const MUTATION_HANDLERS: Record<TodoMutationAction, (state: TodoState, operation: object) => Effect.Effect<string, TodoStateError>> = {
  add: (state, op) =>
    Effect.gen(function* () {
      const todo = yield* addTodoEffect(state, yield* requiredTextEffect(op), ownProp(op, "parentId"));
      return `Added #${todo.id}: ${todo.text}`;
    }),
  update: (state, op) =>
    Effect.gen(function* () {
      const todo = yield* updateTodoEffect(state, yield* requiredIdEffect(op), yield* requiredTextEffect(op));
      return `Updated #${todo.id}: ${todo.text}`;
    }),
  move: (state, op) =>
    Effect.gen(function* () {
      const todo = yield* moveTodoEffect(state, yield* requiredIdEffect(op), ownProp(op, "parentId"));
      return `Moved #${todo.id}${todo.parentId === undefined ? " to top level" : ` under #${todo.parentId}`}`;
    }),
  start: (state, op) =>
    Effect.gen(function* () {
      const todo = yield* setStatusWithAncestorsEffect(state, yield* requiredIdEffect(op), "in_progress");
      return `Started #${todo.id}: ${todo.text}`;
    }),
  pause: (state, op) =>
    Effect.gen(function* () {
      const todo = yield* setStatusWithAncestorsEffect(state, yield* requiredIdEffect(op), "pending");
      return `Paused #${todo.id}: ${todo.text}`;
    }),
  complete: (state, op) =>
    Effect.gen(function* () {
      const id = yield* requiredIdEffect(op);
      return `Completed #${id}${pluralNested(yield* completeTodoEffect(state, id))}`;
    }),
  reopen: (state, op) =>
    Effect.gen(function* () {
      const id = yield* requiredIdEffect(op);
      return `Reopened #${id}${pluralNested(yield* reopenTodoEffect(state, id))}`;
    }),
  remove: (state, op) =>
    Effect.gen(function* () {
      const id = yield* requiredIdEffect(op);
      return `Removed #${id}${pluralNested(yield* removeTodoEffect(state, id))}`;
    }),
  clear_completed: (state) => Effect.sync(() => formatClearCompleted(state)),
};

export function applyTodoMutationEffect(state: TodoState, operation: unknown): Effect.Effect<string, TodoStateError> {
  if (!isPlainRecord(operation)) return stateFail("invalid_operation", "operation must be an object");
  const rawAction = ownProp(operation, "action");
  const decoded = decodeTodoAction(rawAction);
  if (!Result.isSuccess(decoded)) return stateFail("invalid_operation", `Unknown todo action: ${String(rawAction)}`);
  return MUTATION_HANDLERS[decoded.success](state, operation);
}

export function applyTodoMutation(state: TodoState, operation: TodoMutation): string {
  return runTodoStateSync(applyTodoMutationEffect(state, operation));
}

export function applyTodoBatchEffect(state: TodoState, operations: unknown): Effect.Effect<string[], TodoStateError> {
  return Effect.gen(function* () {
    if (!Array.isArray(operations) || operations.length === 0) {
      return yield* stateFail("batch_failed", "operations cannot be empty");
    }
    if (operations.length > MAX_BATCH_OPERATIONS) {
      return yield* stateFail("limit_exceeded", `Batch cannot exceed ${MAX_BATCH_OPERATIONS} operations`);
    }
    const draft = yield* cloneStateEffect(state);
    const messages: string[] = [];
    for (const [index, operation] of operations.entries()) {
      if (!isPlainRecord(operation)) {
        return yield* stateFail("batch_failed", `Batch operation ${index + 1} failed: operation must be an object. No changes applied.`);
      }
      const actionLabel = String(ownProp(operation, "action"));
      const msg = yield* applyTodoMutationEffect(draft, operation).pipe(
        Effect.mapError(
          (err) =>
            new TodoStateError({
              code: "batch_failed",
              message: `Batch operation ${index + 1} (${actionLabel}) failed: ${err.message}. No changes applied.`,
            }),
        ),
      );
      messages.push(msg);
    }
    state.items = draft.items;
    state.nextId = draft.nextId;
    return messages;
  });
}

export function applyTodoBatch(state: TodoState, operations: TodoMutation[]): string[] {
  return runTodoStateSync(applyTodoBatchEffect(state, operations));
}

function groupByParent(items: readonly TodoItem[]): Map<number | undefined, TodoItem[]> {
  const byParent = new Map<number | undefined, TodoItem[]>();
  for (const candidate of items) {
    const siblings = byParent.get(candidate.parentId) ?? [];
    siblings.push(candidate);
    byParent.set(candidate.parentId, siblings);
  }
  for (const siblings of byParent.values()) siblings.sort((a, b) => a.id - b.id);
  return byParent;
}

function clampLimit(limit: number): number {
  if (limit === Number.POSITIVE_INFINITY) return Number.POSITIVE_INFINITY;
  return typeof limit === "number" && Number.isFinite(limit) ? Math.max(0, Math.floor(limit)) : 0;
}

export function orderedTodos(
  state: TodoState,
  includeCompleted = true,
  limit = Number.POSITIVE_INFINITY,
  offset = 0,
): Array<{ item: TodoItem; depth: number }> {
  const safeOffset = typeof offset === "number" && Number.isFinite(offset) ? Math.max(0, Math.floor(offset)) : 0;
  const safeLimit = clampLimit(limit);
  const byParent = groupByParent(state.items);
  const stack = [...(byParent.get(undefined) ?? [])].reverse().map((candidate) => ({ item: candidate, depth: 0 }));
  const ordered: Array<{ item: TodoItem; depth: number }> = [];
  const visited = new Set<number>();
  let visibleIndex = 0;
  while (stack.length > 0 && ordered.length < safeLimit) {
    const row = stack.pop()!;
    if (visited.has(row.item.id)) continue;
    visited.add(row.item.id);
    if (!includeCompleted && row.item.status === "completed") continue;
    if (visibleIndex >= safeOffset) ordered.push(row);
    visibleIndex += 1;
    const children = byParent.get(row.item.id) ?? [];
    for (let index = children.length - 1; index >= 0; index -= 1) {
      stack.push({ item: children[index]!, depth: row.depth + 1 });
    }
  }
  return ordered;
}

export function todoCounts(state: TodoState): { pending: number; inProgress: number; completed: number } {
  const counts = { pending: 0, inProgress: 0, completed: 0 };
  for (const todo of state.items) {
    if (todo.status === "pending") counts.pending += 1;
    else if (todo.status === "in_progress") counts.inProgress += 1;
    else counts.completed += 1;
  }
  return counts;
}

export function formatTodoCounts(state: TodoState): string {
  const counts = todoCounts(state);
  return `TODO: ${counts.inProgress} active, ${counts.pending} pending, ${counts.completed} completed`;
}

export function formatRows(rows: Array<{ item: TodoItem; depth: number }>): string {
  return rows
    .map(({ item: todo, depth }) => {
      const marker = todo.status === "in_progress" ? ">" : todo.status === "completed" ? "x" : "-";
      const safeDepth = Number.isFinite(depth) && depth > 0 ? Math.floor(depth) : 0;
      const indent = `${"  ".repeat(Math.min(safeDepth, MAX_RENDER_DEPTH))}${safeDepth > MAX_RENDER_DEPTH ? "… " : ""}`;
      return `${indent}${marker} #${todo.id} ${todo.text}`;
    })
    .join("\n");
}

export function formatTodoPage(state: TodoState, offset = 0, limit = LIST_PAGE_LIMIT): string {
  if (state.items.length === 0) return "No todos";
  const header = formatTodoCounts(state);
  const counts = todoCounts(state);
  const open = counts.inProgress + counts.pending;
  if (open === 0) return header;
  const start = Number.isFinite(offset) ? Math.max(0, Math.floor(offset)) : 0;
  const pageSize = Number.isFinite(limit) ? Math.min(LIST_PAGE_LIMIT, Math.max(1, Math.floor(limit))) : LIST_PAGE_LIMIT;
  const rows = orderedTodos(state, false, pageSize, start);
  if (rows.length === 0) return `${header}\nNo open todos at offset ${start}; ${open} open`;
  const completed = counts.completed > 0 ? `\n… ${counts.completed} completed not shown` : "";
  const page = `${header}\n${formatRows(rows)}${completed}`;
  if (start === 0 && rows.length === open) return page;
  return `${page}\nShowing ${start + 1}-${start + rows.length} of ${open} open`;
}

function shorten(text: string): string {
  const characters = [...text];
  return characters.length <= CONTEXT_TEXT_LENGTH ? text : `${characters.slice(0, CONTEXT_TEXT_LENGTH - 1).join("")}…`;
}

export function formatTodoContext(state: TodoState): string {
  if (state.items.length === 0) return "No todos";
  const counts = todoCounts(state);
  const active = state.items.filter((todo) => todo.status === "in_progress").sort((a, b) => a.id - b.id);
  const pending = state.items.filter((todo) => todo.status === "pending").sort((a, b) => a.id - b.id);
  const shown = [...active.slice(0, CONTEXT_ITEMS_PER_STATUS), ...pending.slice(0, CONTEXT_ITEMS_PER_STATUS)];
  if (shown.length === 0) return formatTodoCounts(state);
  const lines = shown.map((todo) => {
    const marker = todo.status === "in_progress" ? ">" : "-";
    return `${marker} #${todo.id} ${shorten(todo.text)}${todo.parentId === undefined ? "" : ` (under #${todo.parentId})`}`;
  });
  const hiddenActive = counts.inProgress - Math.min(counts.inProgress, CONTEXT_ITEMS_PER_STATUS);
  const hiddenPending = counts.pending - Math.min(counts.pending, CONTEXT_ITEMS_PER_STATUS);
  if (hiddenActive + hiddenPending > 0) {
    const hidden = [hiddenActive > 0 ? `${hiddenActive} active` : "", hiddenPending > 0 ? `${hiddenPending} pending` : ""].filter(Boolean).join(" and ");
    lines.push(`… ${hidden} not shown; use todo_list list to page through the open items`);
  }
  return `${formatTodoCounts(state)}\n${lines.join("\n")}`;
}
