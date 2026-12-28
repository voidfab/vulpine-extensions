// todo-list: pi-todo-list's `todo_list` tool over a file.
//
// The list is a 0600 JSON file under ~/.local/state/vulpine/todo-list/ (or VULPINE_TODO_LIST_FILE), one per working
// directory, behind an exclusive lock file.
//
//   VULPINE_TODO_LIST=1 pi -e pi/todo-list/index.ts

import { Type } from "typebox";
import { createHash, randomBytes } from "node:crypto";
import { constants as fsConstants, existsSync, promises as fs, statSync } from "node:fs";
import path from "node:path";
import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import {
  LIST_PAGE_LIMIT,
  MAX_BATCH_OPERATIONS,
  TODO_MUTATIONS,
  TODO_TEXT_LIMIT,
  TodoStateError,
  applyTodoBatchEffect,
  applyTodoMutationEffect,
  cloneStateEffect,
  emptyState,
  formatRows,
  formatTodoContext,
  formatTodoCounts,
  formatTodoPage,
  orderedTodos,
  todoCounts,
  unwrapTodoExit,
  type TodoState,
} from "./todo-state.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

function envValue(name: string, env: Record<string, string | undefined> = process.env): string | undefined {
  if (!env || typeof env !== "object") return undefined;
  const value = ownProp(env, name);
  return typeof value === "string" ? value : undefined;
}

// herdr 0.8 numbers the workspace (`w1:pJ`), 0.9 letters it (`wB:p1`)
export const HERDR_PANE_ID_RE = /^w[0-9A-Za-z]{1,12}:p[0-9A-Za-z]{1,24}$/;
export const FILE_VERSION = 1;
const ACTIONS = ["list", ...TODO_MUTATIONS, "batch"] as const;
const TODO_CONTEXT_TYPE = "todo-list-context";
const LOCK_WAIT_MS = 5_000;
const LOCK_STALE_MS = 15_000;
const LOCK_RETRY_MS = 15;
export const MAX_TODO_FILE_BYTES = 2 * 1024 * 1024;

const TodoFileVersionSchema = Schema.Literal(FILE_VERSION);
export const TodoPaneGateSchema = Schema.Struct({
  HERDR_ENV: Schema.Literal("1"),
  HERDR_PANE_ID: Schema.String.check(Schema.makeFilter((s) => HERDR_PANE_ID_RE.test(s))),
});
export const TodoSafePathSchema = Schema.String.check(Schema.makeFilter((s) => !s.includes("\0")));
export const TodoPersistedEnvelopeSchema = Schema.Struct({
  version: TodoFileVersionSchema,
  items: Schema.Array(Schema.Unknown),
  nextId: Schema.optionalKey(Schema.Unknown),
});
const decodeTodoPaneGate = Schema.decodeUnknownResult(TodoPaneGateSchema);
const decodeSafePath = Schema.decodeUnknownResult(TodoSafePathSchema);
const decodePersistedEnvelope = Schema.decodeUnknownResult(TodoPersistedEnvelopeSchema);

export class TodoListIoError extends Data.TaggedError("TodoListIoError")<{
  readonly reason: "invalid_path" | "symlink" | "non_regular" | "lock_busy" | "unreadable" | "io_failed";
  readonly message: string;
}> {}

export class TodoListParamsError extends Data.TaggedError("TodoListParamsError")<{
  readonly message: string;
}> {}

export type TodoListFailure = TodoListIoError | TodoListParamsError | TodoStateError;

export type TodoFileRead = { readonly state: TodoState; readonly unreadable: boolean };

export type TodoStoreServiceShape = {
  readonly read: (file: string) => Effect.Effect<TodoFileRead, TodoListIoError>;
  readonly write: (file: string, state: TodoState) => Effect.Effect<void, TodoListIoError>;
  readonly ensureDir: (dir: string) => Effect.Effect<void, TodoListIoError>;
  readonly moveAside: (file: string, aside: string) => Effect.Effect<void, TodoListIoError>;
  readonly acquireLock: (lock: string) => Effect.Effect<() => Effect.Effect<void>, TodoListIoError>;
  readonly nowIso: () => Effect.Effect<string>;
};

export class TodoStoreService extends Context.Service<TodoStoreService, TodoStoreServiceShape>()(
  "vulpine/vulpine-todo-list/TodoStoreService",
) {}

export function makeTodoStoreLayer(impl: TodoStoreServiceShape): Layer.Layer<TodoStoreService> {
  return Layer.succeed(TodoStoreService, impl);
}

/** A Google-compatible string enum (what pi-ai's StringEnum builds), without the pi-ai import. */
function stringEnum<T extends readonly string[]>(values: T, options: JsonRecord = {}) {
  return Type.Unsafe<T[number]>({ type: "string", enum: [...values], ...options });
}

const Mutation = Type.Object({
  action: stringEnum(TODO_MUTATIONS),
  id: Type.Optional(Type.Integer({ minimum: 1 })),
  text: Type.Optional(Type.String({ minLength: 1, maxLength: TODO_TEXT_LIMIT })),
  parentId: Type.Optional(Type.Integer({ minimum: 1 })),
});

const Params = Type.Object({
  action: stringEnum(ACTIONS),
  id: Type.Optional(Type.Integer({ minimum: 1, description: "Todo ID for update, move, start, pause, complete, reopen, or remove" })),
  text: Type.Optional(Type.String({ minLength: 1, maxLength: TODO_TEXT_LIMIT, description: "Concise todo text for add or update" })),
  parentId: Type.Optional(Type.Integer({ minimum: 1, description: "Parent todo ID for add or move; omit on move to make it top-level" })),
  operations: Type.Optional(Type.Array(Mutation, { minItems: 1, maxItems: MAX_BATCH_OPERATIONS, description: "Required for batch. Ordered mutations applied atomically" })),
  offset: Type.Optional(Type.Integer({ minimum: 0, description: "Zero-based offset into the open items" })),
  limit: Type.Optional(Type.Integer({ minimum: 1, maximum: LIST_PAGE_LIMIT, description: `Page size for open items (default and maximum ${LIST_PAGE_LIMIT})` })),
});

export function enabled(env: NodeJS.ProcessEnv = process.env): boolean {
  if (!env || typeof env !== "object") return false;
  if (envValue("VULPINE_TODO_LIST", env) === "1") return true;
  return Result.isSuccess(
    decodeTodoPaneGate({
      HERDR_ENV: ownProp(env, "HERDR_ENV"),
      HERDR_PANE_ID: ownProp(env, "HERDR_PANE_ID"),
    }),
  );
}

function errnoCode(error: unknown): string | undefined {
  return error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : undefined;
}

function ownProp(obj: object, key: string): unknown {
  return Object.hasOwn(obj, key) ? Reflect.get(obj, key) : undefined;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function isPlainObject(value: unknown): value is object {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

export function todoFileForEffect(env: NodeJS.ProcessEnv, cwd: string): Effect.Effect<string, TodoListIoError> {
  return Effect.gen(function* () {
    const named = envValue("VULPINE_TODO_LIST_FILE", env)?.trim();
    if (named) {
      if (Result.isFailure(decodeSafePath(named))) {
        return yield* Effect.fail(new TodoListIoError({ reason: "invalid_path", message: "Invalid todo file path" }));
      }
      return named;
    }
    const safeCwd = decodeSafePath(cwd);
    if (Result.isFailure(safeCwd)) {
      return yield* Effect.fail(new TodoListIoError({ reason: "invalid_path", message: "Invalid todo cwd path" }));
    }
    const rawHome = env && typeof env === "object" ? ownProp(env, "HOME") : undefined;
    const safeHome = decodeSafePath(typeof rawHome === "string" ? rawHome : "/");
    if (Result.isFailure(safeHome)) {
      return yield* Effect.fail(new TodoListIoError({ reason: "invalid_path", message: "Invalid HOME path" }));
    }
    const resolved = path.resolve(safeCwd.success);
    const base = path.basename(resolved).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "") || "root";
    const digest = createHash("sha256").update(resolved).digest("hex").slice(0, 12);
    return path.join(stateRootIn(safeHome.success), "todo-list", `${base.slice(0, 40)}-${digest}.json`);
  });
}

/** The list for a working directory: readable base name plus a short digest of the full path. */
export function todoFileFor(env: NodeJS.ProcessEnv, cwd: string): string {
  return unwrapTodoExit(Effect.runSyncExit(todoFileForEffect(env, cwd)));
}

/** The state folder under `home`: `.local/state/vulpine`. */
function stateRootIn(home: string): string {
  return path.join(home, ".local", "state", "vulpine");
}

export function parsePersistedTodoJsonEffect(raw: string): Effect.Effect<TodoState, TodoListIoError | TodoStateError> {
  return Effect.gen(function* () {
    if (typeof raw !== "string" || Buffer.byteLength(raw, "utf8") > MAX_TODO_FILE_BYTES) {
      return yield* Effect.fail(new TodoListIoError({ reason: "unreadable", message: "Invalid or oversized persisted todo payload" }));
    }
    const parsed = yield* Effect.try({
      try: (): unknown => JSON.parse(raw),
      catch: (error) => new TodoListIoError({ reason: "unreadable", message: errorMessage(error) }),
    });
    if (!isPlainObject(parsed)) {
      return yield* Effect.fail(new TodoListIoError({ reason: "unreadable", message: "Invalid persisted todo envelope" }));
    }
    const ownEnvelope = Object.hasOwn(parsed, "nextId")
      ? { version: ownProp(parsed, "version"), items: ownProp(parsed, "items"), nextId: ownProp(parsed, "nextId") }
      : { version: ownProp(parsed, "version"), items: ownProp(parsed, "items") };
    const envelope = decodePersistedEnvelope(ownEnvelope);
    if (Result.isFailure(envelope)) {
      return yield* Effect.fail(new TodoListIoError({ reason: "unreadable", message: "Invalid persisted todo envelope" }));
    }
    return yield* cloneStateEffect({ items: envelope.success.items, nextId: envelope.success.nextId });
  });
}

type RawTodoFileOutcome = { readonly kind: "missing" } | { readonly kind: "oversized" } | { readonly kind: "raw"; readonly raw: string };

async function readHandleBoundedUtf8(handle: fs.FileHandle, maxBytes: number): Promise<string | null> {
  const chunks: Buffer[] = [];
  let total = 0;
  const scratch = Buffer.allocUnsafe(Math.min(16_384, maxBytes + 1));
  for (;;) {
    const remaining = maxBytes + 1 - total;
    if (remaining <= 0) return null;
    const { bytesRead } = await handle.read(scratch, 0, Math.min(scratch.length, remaining), null);
    if (bytesRead === 0) break;
    total += bytesRead;
    if (total > maxBytes) return null;
    chunks.push(Buffer.from(scratch.subarray(0, bytesRead)));
  }
  return Buffer.concat(chunks, total).toString("utf8");
}

async function readRegularTodoRaw(file: string): Promise<RawTodoFileOutcome> {
  if (Result.isFailure(decodeSafePath(file))) {
    throw new TodoListIoError({ reason: "invalid_path", message: "Invalid todo file path" });
  }
  let handle: fs.FileHandle;
  try {
    handle = await fs.open(file, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK);
  } catch (error) {
    const code = errnoCode(error);
    if (code === "ENOENT") return { kind: "missing" };
    if (code === "ELOOP") throw new TodoListIoError({ reason: "symlink", message: "Refusing symlink todo file" });
    throw new TodoListIoError({ reason: "io_failed", message: errorMessage(error) });
  }
  try {
    const stat = await handle.stat();
    if (!stat.isFile()) throw new TodoListIoError({ reason: "non_regular", message: "Refusing non-regular todo file" });
    const uid = typeof process.getuid === "function" ? process.getuid() : null;
    if (uid !== null && stat.uid !== uid) {
      throw new TodoListIoError({ reason: "io_failed", message: "Refusing todo file owned by another user" });
    }
    if (stat.size > MAX_TODO_FILE_BYTES) return { kind: "oversized" };
    const raw = await readHandleBoundedUtf8(handle, MAX_TODO_FILE_BYTES);
    if (raw === null) return { kind: "oversized" };
    return { kind: "raw", raw };
  } finally {
    await handle.close();
  }
}

function readRegularTodoFileEffect(file: string): Effect.Effect<TodoFileRead, TodoListIoError> {
  return Effect.gen(function* () {
    const outcome = yield* Effect.tryPromise({ try: () => readRegularTodoRaw(file), catch: toIoError });
    if (outcome.kind === "missing") return { state: emptyState(), unreadable: false };
    if (outcome.kind === "oversized") return { state: emptyState(), unreadable: true };
    const decoded = yield* Effect.result(parsePersistedTodoJsonEffect(outcome.raw));
    return Result.isSuccess(decoded) ? { state: decoded.success, unreadable: false } : { state: emptyState(), unreadable: true };
  });
}

async function writeRegularTodoFile(file: string, state: TodoState): Promise<void> {
  if (Result.isFailure(decodeSafePath(file))) {
    throw new TodoListIoError({ reason: "invalid_path", message: "Invalid todo file path" });
  }
  try {
    const existing = await fs.lstat(file);
    if (existing.isSymbolicLink()) throw new TodoListIoError({ reason: "symlink", message: "Refusing symlink todo file" });
    if (!existing.isFile()) throw new TodoListIoError({ reason: "non_regular", message: "Refusing non-regular todo file" });
  } catch (error) {
    if (error instanceof TodoListIoError) throw error;
    if (errnoCode(error) !== "ENOENT") throw toIoError(error);
  }
  const tmp = `${file}.${process.pid}.${randomBytes(12).toString("hex")}.tmp`;
  const body = `${JSON.stringify({ version: FILE_VERSION, nextId: state.nextId, items: state.items }, null, 1)}\n`;
  let handle: fs.FileHandle | null = null;
  try {
    handle = await fs.open(tmp, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW, 0o600);
    await handle.chmod(0o600);
    await handle.writeFile(body, "utf8");
    await handle.close();
    handle = null;
    await fs.rename(tmp, file);
  } catch (error) {
    if (handle) await handle.close();
    await fs.rm(tmp, { force: true }).catch(() => {
      /* REASON: best-effort cleanup of temp file after failed write */
    });
    throw error;
  }
}

type LockProbe = "acquired" | "retry" | "wait";

async function probeLockOnce(lock: string): Promise<LockProbe> {
  if (Result.isFailure(decodeSafePath(lock))) {
    throw new TodoListIoError({ reason: "invalid_path", message: "Invalid todo lock path" });
  }
  try {
    const handle = await fs.open(lock, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW, 0o600);
    await handle.close();
    return "acquired";
  } catch (error) {
    const code = errnoCode(error);
    if (code === "ELOOP") throw new TodoListIoError({ reason: "symlink", message: "Refusing symlink todo lock file" });
    if (code !== "EEXIST") throw new TodoListIoError({ reason: "io_failed", message: errorMessage(error) });
  }
  let stat: Awaited<ReturnType<typeof fs.lstat>>;
  try {
    stat = await fs.lstat(lock);
  } catch {
    /* REASON: lock file vanished or raced between open and lstat */
    return "retry";
  }
  if (stat.isSymbolicLink()) throw new TodoListIoError({ reason: "symlink", message: "Refusing symlink todo lock file" });
  if (!stat.isFile()) throw new TodoListIoError({ reason: "non_regular", message: "Refusing non-regular todo lock file" });
  const now = Date.now();
  if (Number.isFinite(now) && Number.isFinite(stat.mtimeMs) && now - stat.mtimeMs > LOCK_STALE_MS) {
    await fs.rm(lock, { force: true }).catch(() => {
      /* REASON: stale lock removal may race with another holder */
    });
    return "retry";
  }
  return "wait";
}

function toIoError(error: unknown): TodoListIoError {
  return error instanceof TodoListIoError ? error : new TodoListIoError({ reason: "io_failed", message: errorMessage(error) });
}

function acquireLockLiveEffect(lock: string): Effect.Effect<() => Effect.Effect<void>, TodoListIoError> {
  return Effect.gen(function* () {
    const startMs = Date.now();
    const deadline = Number.isFinite(startMs) ? startMs + LOCK_WAIT_MS : Number.NaN;
    for (;;) {
      const outcome = yield* Effect.tryPromise({ try: () => probeLockOnce(lock), catch: toIoError });
      if (outcome === "acquired") {
        return () => Effect.promise(() => fs.rm(lock, { force: true }).catch(() => {
          /* REASON: lock release cleanup is best-effort */
        }));
      }
      if (outcome === "retry") continue;
      const nowMs = Date.now();
      if (!Number.isFinite(deadline) || !Number.isFinite(nowMs) || nowMs > deadline) {
        return yield* Effect.fail(
          new TodoListIoError({
            reason: "lock_busy",
            message: "the todo list is busy (another pi holds its lock); try again",
          }),
        );
      }
      yield* Effect.sleep(Duration.millis(LOCK_RETRY_MS));
    }
  });
}

const todoStoreServiceLive: Layer.Layer<TodoStoreService> = makeTodoStoreLayer({
  read: readRegularTodoFileEffect,
  write: (file, state) => Effect.tryPromise({ try: () => writeRegularTodoFile(file, state), catch: toIoError }),
  ensureDir: (dir) => Effect.tryPromise({ try: () => fs.mkdir(dir, { recursive: true, mode: 0o700 }).then(() => undefined), catch: toIoError }),
  moveAside: (file, aside) => Effect.tryPromise({ try: () => fs.rename(file, aside), catch: toIoError }),
  acquireLock: acquireLockLiveEffect,
  nowIso: () => Effect.sync(() => new Date().toISOString()),
});

async function runTodoBoundary<A>(program: Effect.Effect<A, TodoListFailure, TodoStoreService>): Promise<A> {
  return unwrapTodoExit(await Effect.runPromiseExit(Effect.provide(program, todoStoreServiceLive)));
}

export function readTodoFileEffect(file: string): Effect.Effect<TodoFileRead, TodoListIoError, TodoStoreService> {
  return Effect.gen(function* () {
    const store = yield* TodoStoreService;
    return yield* store.read(file);
  });
}

function withLockedTodoEffect<T>(
  file: string,
  fn: (state: TodoState) => Effect.Effect<T, TodoListFailure>,
  write: boolean,
): Effect.Effect<{ value: T; warning?: string }, TodoListFailure, TodoStoreService> {
  return Effect.gen(function* () {
    if (Result.isFailure(decodeSafePath(file))) {
      return yield* Effect.fail(new TodoListIoError({ reason: "invalid_path", message: "Invalid todo file path" }));
    }
    const store = yield* TodoStoreService;
    yield* store.ensureDir(path.dirname(file));
    return yield* Effect.acquireUseRelease(
      store.acquireLock(`${file}.lock`),
      () =>
        Effect.gen(function* () {
          const read = yield* store.read(file);
          let warning: string | undefined;
          if (read.unreadable) {
            const iso = yield* store.nowIso();
            const aside = `${file}.unreadable-${iso.replace(/[:.]/g, "-")}`;
            yield* store.moveAside(file, aside);
            warning = `Warning: the todo file was unreadable; it was moved aside to ${aside} and a new list started.`;
          }
          const value = yield* fn(read.state);
          if (write || read.unreadable) {
            const validated = yield* cloneStateEffect(read.state);
            yield* store.write(file, validated);
          }
          return { value, warning };
        }),
      (release) => release(),
    );
  });
}

export function withTodoFileEffect<T>(
  file: string,
  fn: (state: TodoState) => T,
  write: boolean,
): Effect.Effect<{ value: T; warning?: string }, TodoListFailure, TodoStoreService> {
  return withLockedTodoEffect(file, (state) => Effect.sync(() => fn(state)), write);
}

/** Reads the list without changing anything. Refuses symlinks/non-regular files; unreadable or oversized files read as empty with `unreadable` set. */
export function readTodoFile(file: string): Promise<TodoFileRead> {
  return runTodoBoundary(readTodoFileEffect(file));
}

/** Runs `fn` on the list under the lock; writes the result back when `write` and `fn` did not throw. */
export function withTodoFile<T>(file: string, fn: (state: TodoState) => T, write: boolean): Promise<{ value: T; warning?: string }> {
  return runTodoBoundary(withTodoFileEffect(file, fn, write));
}

export async function mutateTodoFile(file: string, fn: (state: TodoState) => string): Promise<{ message: string; warning?: string }> {
  const { value, warning } = await withTodoFile(file, fn, true);
  return { message: value, warning };
}

function applyToolActionEffect(
  state: TodoState,
  action: unknown,
  params: object,
): Effect.Effect<string, TodoListFailure> {
  return Effect.gen(function* () {
    if (action === "batch") {
      const rawOps = ownProp(params, "operations");
      if (!rawOps) return yield* Effect.fail(new TodoListParamsError({ message: "operations is required for batch" }));
      const messages = yield* applyTodoBatchEffect(state, rawOps);
      return `Applied ${messages.length} operation(s):\n${messages.map((line) => `- ${line}`).join("\n")}`;
    }
    const draft = yield* cloneStateEffect(state);
    const rawId = ownProp(params, "id");
    const rawText = ownProp(params, "text");
    const rawParentId = ownProp(params, "parentId");
    const message = yield* applyTodoMutationEffect(draft, {
      action,
      ...(rawId !== undefined ? { id: rawId } : {}),
      ...(rawText !== undefined ? { text: rawText } : {}),
      ...(rawParentId !== undefined ? { parentId: rawParentId } : {}),
    });
    state.items = draft.items;
    state.nextId = draft.nextId;
    return message;
  });
}

export function executeTodoListEffect(
  file: string,
  params: unknown,
  onStatus?: (state: TodoState) => void,
): Effect.Effect<{ content: Array<{ type: "text"; text: string }>; details: { file: string } }, TodoListFailure, TodoStoreService> {
  return Effect.gen(function* () {
    if (!params || typeof params !== "object" || Array.isArray(params)) {
      return yield* Effect.fail(new TodoListParamsError({ message: "todo_list params must be an object" }));
    }
    const action = ownProp(params, "action");
    let result: { value: string; warning?: string };
    if (action === "list") {
      const rawOffset = ownProp(params, "offset");
      const rawLimit = ownProp(params, "limit");
      result = yield* withLockedTodoEffect(
        file,
        (state) =>
          Effect.sync(() =>
            formatTodoPage(state, typeof rawOffset === "number" ? rawOffset : 0, typeof rawLimit === "number" ? rawLimit : LIST_PAGE_LIMIT),
          ),
        false,
      );
    } else {
      result = yield* withLockedTodoEffect(
        file,
        (state) =>
          Effect.gen(function* () {
            const message = yield* applyToolActionEffect(state, action, params);
            if (onStatus) {
              try {
                onStatus(state);
              } catch {
                /* REASON: UI status bar refresh must never roll back a persisted mutation */
              }
            }
            return `${message}\n${formatTodoCounts(state)}`;
          }),
        true,
      );
    }
    const notice = result.warning ? `${result.warning}\n` : "";
    return { content: [{ type: "text", text: `${notice}${result.value}` }], details: { file } };
  });
}

type Ctx = { cwd?: string; hasUI?: boolean; ui?: any; sessionManager?: { getBranch(): Array<{ type: string; customType?: string }> } };

function needsTodoContext(ctx: Ctx): boolean {
  const branch = ctx.sessionManager?.getBranch() ?? [];
  for (let index = branch.length - 1; index >= 0; index -= 1) {
    const entry = branch[index]!;
    if (entry.type === "custom_message" && entry.customType === TODO_CONTEXT_TYPE) return false;
    if (entry.type === "context_window") return false;
    if (entry.type === "compaction") return true;
  }
  return false;
}

function todoContextMessage(state: TodoState) {
  return {
    customType: TODO_CONTEXT_TYPE,
    content: `[TODO LIST - state after compaction]\n${formatTodoContext(state)}\nKeep this list current with todo_list.`,
    display: false,
  };
}

const hasTodoHistory = (state: TodoState) => state.items.length > 0 || state.nextId > 1;

export default function vulpineTodoList(pi: any, env: NodeJS.ProcessEnv = process.env): void {
  if (!enabled(env)) return;
  const fileFor = (ctx: Ctx) => todoFileFor(env, ctx.cwd ?? process.cwd());

  const updateStatus = (ctx: Ctx, state: TodoState): void => {
    if (!ctx.hasUI) return;
    const counts = todoCounts(state);
    const open = counts.inProgress + counts.pending;
    ctx.ui.setStatus("todo-list", open === 0 ? undefined : ctx.ui.theme.fg("accent", `todo ${counts.inProgress} active · ${counts.pending} pending`));
  };

  pi.on("session_start", async (_event: unknown, ctx: Ctx) => {
    try {
      updateStatus(ctx, (await readTodoFile(fileFor(ctx))).state);
    } catch {
      /* REASON: status bar refresh on session_start is best-effort */
    }
  });

  // After a compaction the model has lost the list it saw; give it one bounded summary.
  pi.on("before_agent_start", async (_event: unknown, ctx: Ctx) => {
    if (!needsTodoContext(ctx)) return undefined;
    try {
      const { state } = await readTodoFile(fileFor(ctx));
      if (!hasTodoHistory(state)) return undefined;
      return { message: todoContextMessage(state) };
    } catch {
      /* REASON: unreadable or symlinked todo file must not crash agent startup */
      return undefined;
    }
  });

  pi.on("session_compact", async (event: { willRetry?: boolean }, ctx: Ctx) => {
    if (!event?.willRetry) return;
    try {
      const { state } = await readTodoFile(fileFor(ctx));
      if (hasTodoHistory(state)) pi.sendMessage(todoContextMessage(state), { deliverAs: "steer" });
    } catch {
      /* REASON: unreadable or symlinked todo file must not crash compaction recovery */
    }
  });

  pi.registerTool({
    name: "todo_list",
    label: "Todo List",
    description: "Manage a persistent nested todo list with pending, in-progress, and completed items, including atomic batches. The list is kept in a file per working directory, so it survives new sessions. list returns the open items and counts the completed ones",
    promptSnippet: "Track persistent pending, in-progress, and completed work across sessions and context compaction",
    promptGuidelines: [
      "Use todo_list at the start or resumption of multi-step work: list first, since an earlier session may have left items open. Start items before working, complete them after verification, and pause interrupted work.",
      "Keep todo_list items concise and batch related mutations into one call. Leave no item open when you report multi-step work finished; the counts in each result cover that without an extra call.",
      "Starting, pausing, or reopening a nested todo reopens completed ancestors.",
    ],
    parameters: Params,
    async execute(_toolCallId: string, params: unknown, _signal: unknown, _onUpdate: unknown, ctx: Ctx) {
      return runTodoBoundary(executeTodoListEffect(fileFor(ctx), params, (state) => updateStatus(ctx, state)));
    },
  });

  pi.registerCommand("todos", {
    description: "Show open todos, or /todos all for completed ones too",
    handler: async (args: string, ctx: Ctx) => {
      if (!ctx.hasUI) return;
      const { state } = await readTodoFile(fileFor(ctx));
      const command = args.trim();
      if (!command) {
        ctx.ui.notify(formatTodoPage(state), "info");
      } else if (command === "all") {
        const rows = orderedTodos(state, true, LIST_PAGE_LIMIT);
        const more = rows.length < state.items.length ? `\nShowing ${rows.length} of ${state.items.length}` : "";
        ctx.ui.notify(rows.length === 0 ? "No todos" : `${formatTodoCounts(state)}\n${formatRows(rows)}${more}`, "info");
      } else {
        ctx.ui.notify("Usage: /todos [all]", "warning");
      }
    },
  });
}
