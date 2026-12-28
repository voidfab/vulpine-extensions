import { afterAll, describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Cause from "effect/Cause";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { promises as fs } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import vulpineTodoList, {
  MAX_TODO_FILE_BYTES,
  TodoListIoError,
  TodoPaneGateSchema,
  TodoPersistedEnvelopeSchema,
  TodoSafePathSchema,
  TodoStoreService,
  enabled,
  executeTodoListEffect,
  makeTodoStoreLayer,
  mutateTodoFile,
  parsePersistedTodoJsonEffect,
  readTodoFile,
  todoFileFor,
  todoFileForEffect,
  withTodoFileEffect,
} from "./index.ts";
import {
  TodoIdSchema,
  TodoMutationActionSchema,
  TodoStateError,
  TodoStatusSchema,
  applyTodoBatchEffect,
  applyTodoMutationEffect,
  cloneStateEffect,
  emptyState,
  formatRows,
  type TodoState,
} from "./todo-state.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

const root = fixtureDir("vulpine-todo-list");
let n = 0;
const freshFile = () => path.join(root, `case-${++n}`, "todo.json");
afterAll(() => removeFixture(root));

type Handler = (event: any, ctx: any) => any;
type Tool = { name: string; execute: (id: string, params: any, signal: unknown, onUpdate: unknown, ctx: any) => Promise<any> };

/** One pi process: the extension registered on a fake API, as a herdr pane pi would load it. */
function loadPi(env: NodeJS.ProcessEnv) {
  const tools: Tool[] = [];
  const handlers = new Map<string, Handler[]>();
  const commands: string[] = [];
  const sent: unknown[] = [];
  vulpineTodoList(
    /* SAFETY: test double supplies fields exercised by this case */ {
      registerTool: (tool: Tool) => tools.push(tool),
      registerCommand: (name: string) => commands.push(name),
      on: (event: string, handler: Handler) => handlers.set(event, [...(handlers.get(event) ?? []), handler]),
      sendMessage: (message: unknown) => sent.push(message),
    } as never,
    env,
  );
  const ctx = (branch: unknown[] = []) => ({ cwd: "/work/vulpine", hasUI: false, sessionManager: { getBranch: () => branch } });
  const call = async (params: JsonRecord) => {
    // pi marks a tool result as an error only when execute throws.
    try {
      const result = await tools[0]!.execute("call-1", params, undefined, undefined, ctx());
      return { text: /* SAFETY: test fixture narrows runtime value to asserted type */ result.content[0].text as string, isError: false, details: result.details };
    } catch (error) {
      return { text: (/* SAFETY: test fixture narrows runtime value to asserted type */ error as Error).message, isError: true, details: undefined };
    }
  };
  const fire = (event: string, payload: unknown, branch: unknown[] = []) =>
    (handlers.get(event) ?? []).map((handler) => handler(payload, ctx(branch)));
  return { tools, commands, call, fire, sent };
}

describe("gate and store location", () => {
  test("loads inside a herdr pane, or when asked for by name; never otherwise", () => {
    expect(enabled({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p3" })).toBe(true);
    expect(enabled({ VULPINE_TODO_LIST: "1" })).toBe(true);
    expect(enabled({ HERDR_ENV: "1" })).toBe(false);
    expect(enabled({})).toBe(false);
    expect(loadPi({}).tools).toEqual([]);
  });

  test("the list lives under the agent state dir, one file per working directory, or where the env says", () => {
    const home = "/home/someone";
    const a = todoFileFor({ HOME: home }, "/work/vulpine");
    const b = todoFileFor({ HOME: home }, "/work/other/vulpine");
    expect(a.startsWith(path.join(home, ".local", "state", "vulpine", "todo-list") + path.sep)).toBe(true);
    expect(path.basename(a)).toMatch(/^vulpine-[a-z0-9]+\.json$/);
    expect(a).not.toBe(b);
    expect(todoFileFor({ HOME: home }, "/work/vulpine")).toBe(a);
    expect(todoFileFor({ HOME: home, VULPINE_TODO_LIST_FILE: "/x/list.json" }, "/work/vulpine")).toBe("/x/list.json");
  });
});

describe("todo_list over a file-backed store", () => {
  test("a list written in one session is there in the next (the 5-minute rotation)", async () => {
    const file = freshFile();
    const env = { VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: file };
    const first = loadPi(env);
    expect(first.tools.map((tool) => tool.name)).toEqual(["todo_list"]);
    expect((await first.call({ action: "add", text: "fix the fleet-probe timeout" })).text).toContain("Added #1: fix the fleet-probe timeout");
    await first.call({ action: "add", text: "mark the wake preroll done" });
    await first.call({ action: "start", id: 1 });

    const second = loadPi(env);
    const listed = await second.call({ action: "list" });
    expect(listed.text).toContain("TODO: 1 active, 1 pending, 0 completed");
    expect(listed.text).toContain("> #1 fix the fleet-probe timeout");
    expect(listed.text).toContain("- #2 mark the wake preroll done");
    const stat = await fs.stat(file);
    expect(stat.mode & 0o777).toBe(0o600);
    expect((await fs.stat(path.dirname(file))).mode & 0o777).toBe(0o700);
  });

  test("mutations answer with the delta and the counts", async () => {
    const pi = loadPi({ VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: freshFile() });
    await pi.call({ action: "add", text: "a" });
    const done = await pi.call({ action: "complete", id: 1 });
    expect(done.text).toBe("Completed #1\nTODO: 0 active, 0 pending, 1 completed");
  });

  test("a failed batch changes nothing on disk", async () => {
    const file = freshFile();
    const pi = loadPi({ VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: file });
    await pi.call({ action: "add", text: "keep me" });
    const before = await fs.readFile(file, "utf8");
    const failed = await pi.call({ action: "batch", operations: [{ action: "add", text: "new" }, { action: "complete", id: 99 }] });
    expect(failed.isError).toBe(true);
    expect(failed.text).toContain("Batch operation 2 (complete) failed: Todo #99 not found. No changes applied.");
    expect(await fs.readFile(file, "utf8")).toBe(before);
  });

  test("two pane pis on the same list do not lose each other's adds", async () => {
    const env = { VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: freshFile() };
    const left = loadPi(env);
    const right = loadPi(env);
    await Promise.all(Array.from({ length: 8 }, (_, i) => [left.call({ action: "add", text: `left ${i}` }), right.call({ action: "add", text: `right ${i}` })]).flat());
    const state = await readTodoFile(env.VULPINE_TODO_LIST_FILE);
    expect(state.state.items.length).toBe(16);
    expect(new Set(state.state.items.map((item) => item.id)).size).toBe(16);
  });

  test("an unreadable file is moved aside, not overwritten, and the agent is told", async () => {
    const file = freshFile();
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(file, "{not json");
    const pi = loadPi({ VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: file });
    const result = await pi.call({ action: "add", text: "after the damage" });
    expect(result.text).toContain("Warning: the todo file was unreadable");
    expect(result.text).toContain("Added #1: after the damage");
    const aside = (await fs.readdir(path.dirname(file))).filter((name) => name.startsWith("todo.json.unreadable-"));
    expect(aside.length).toBe(1);
    expect(await fs.readFile(path.join(path.dirname(file), aside[0]!), "utf8")).toBe("{not json");
  });

  test("a stale lock left by a dead pi does not wedge the list", async () => {
    const file = freshFile();
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(`${file}.lock`, "");
    const old = new Date(Date.now() - 60_000);
    await fs.utimes(`${file}.lock`, old, old);
    const result = await mutateTodoFile(file, (state) => { state.items.push({ id: 1, text: "x", status: "pending" }); state.nextId = 2; return "ok"; });
    expect(result.message).toBe("ok");
    expect((await readTodoFile(file)).state.items.length).toBe(1);
  });
});

describe("context after compaction", () => {
  test("a compacted session gets one bounded summary from the file; a plain one gets none", async () => {
    const env = { VULPINE_TODO_LIST: "1", VULPINE_TODO_LIST_FILE: freshFile() };
    const pi = loadPi(env);
    await pi.call({ action: "add", text: "open item" });
    const [plain] = pi.fire("before_agent_start", {}, [{ type: "message" }]);
    expect(await plain).toBeUndefined();
    const [compacted] = pi.fire("before_agent_start", {}, [{ type: "compaction" }]);
    const injected = await compacted;
    expect(injected.message.customType).toBe("todo-list-context");
    expect(injected.message.display).toBe(false);
    expect(injected.message.content).toContain("- #1 open item");
    const [already] = pi.fire("before_agent_start", {}, [{ type: "compaction" }, { type: "custom_message", customType: "todo-list-context" }]);
    expect(await already).toBeUndefined();
  });
});

describe("Effect v4 layer, schemas, and safety invariants", () => {
  test("schemas validate statuses, actions, and positive safe integer ids", () => {
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoStatusSchema)("in_progress"))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoStatusSchema)("done"))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoMutationActionSchema)("clear_completed"))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoMutationActionSchema)("delete"))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoIdSchema)(1))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoIdSchema)(0))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoIdSchema)(1.5))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoIdSchema)(Number.MAX_SAFE_INTEGER + 2))).toBe(false);
  });

  test("state effects fail with typed TodoStateError on hierarchy, prototype, and batch errors", () => {
    const protoOp = Object.create({ action: "add", text: "inherited" });
    const protoExit = Effect.runSyncExit(applyTodoMutationEffect(emptyState(), protoOp));
    expect(Exit.isFailure(protoExit)).toBe(true);
    if (Exit.isFailure(protoExit)) {
      const err = Cause.findErrorOption(protoExit.cause);
      expect(Option.isSome(err)).toBe(true);
      if (Option.isSome(err)) expect(err.value).toBeInstanceOf(TodoStateError);
    }

    const cycleExit = Effect.runSyncExit(
      cloneStateEffect({
        items: [
          { id: 1, text: "a", status: "pending", parentId: 2 },
          { id: 2, text: "b", status: "pending", parentId: 1 },
        ],
        nextId: 3,
      }),
    );
    expect(Exit.isFailure(cycleExit)).toBe(true);
    if (Exit.isFailure(cycleExit)) {
      const err = Cause.findErrorOption(cycleExit.cause);
      expect(Option.isSome(err) && err.value.code === "invalid_hierarchy").toBe(true);
    }

    const state = emptyState();
    const batchExit = Effect.runSyncExit(
      applyTodoBatchEffect(state, [{ action: "add", text: "rolled back" }, { action: "complete", id: 42 }]),
    );
    expect(Exit.isFailure(batchExit)).toBe(true);
    expect(state.items).toEqual([]);
    expect(state.nextId).toBe(1);
  });

  test("TodoStoreService layer runs mutations in-memory, moves unreadable aside, and always releases lock", async () => {
    let stored: TodoState = emptyState();
    let unreadableNext = true;
    const moved: Array<[string, string]> = [];
    let activeLocks = 0;
    let lockAcquires = 0;
    let lockReleases = 0;

    const layer = makeTodoStoreLayer({
      read: () =>
        Effect.sync(() => {
          const unreadable = unreadableNext;
          unreadableNext = false;
          return { state: { items: stored.items.map((i) => ({ ...i })), nextId: stored.nextId }, unreadable };
        }),
      write: (_file, next) =>
        Effect.sync(() => {
          stored = { items: next.items.map((i) => ({ ...i })), nextId: next.nextId };
        }),
      ensureDir: () => Effect.void,
      moveAside: (file, aside) =>
        Effect.sync(() => {
          moved.push([file, aside]);
        }),
      acquireLock: () =>
        Effect.sync(() => {
          activeLocks += 1;
          lockAcquires += 1;
          return () =>
            Effect.sync(() => {
              activeLocks -= 1;
              lockReleases += 1;
            });
        }),
      nowIso: () => Effect.succeed("2026-12-18T00:00:00.000Z"),
    });

    const added = await Effect.runPromise(
      Effect.provide(executeTodoListEffect("/mock/state/todo.json", { action: "add", text: "layer item" }), layer),
    );
    expect(added.content[0]?.text).toContain("Warning: the todo file was unreadable");
    expect(added.content[0]?.text).toContain("Added #1: layer item");
    expect(moved).toEqual([["/mock/state/todo.json", "/mock/state/todo.json.unreadable-2026-12-18T00-00-00-000Z"]]);
    expect(stored.items).toHaveLength(1);
    expect(activeLocks).toBe(0);

    const failedExit = await Effect.runPromiseExit(
      Effect.provide(
        withTodoFileEffect(
          "/mock/state/todo.json",
          () => {
            throw new Error("boom");
          },
          true,
        ),
        layer,
      ),
    );
    expect(Exit.isFailure(failedExit)).toBe(true);
    expect(activeLocks).toBe(0);
    expect(lockAcquires).toBe(2);
    expect(lockReleases).toBe(2);

    const symlinkLayer = makeTodoStoreLayer({
      read: () => Effect.fail(new TodoListIoError({ reason: "symlink", message: "Refusing symlink todo file" })),
      write: () => Effect.void,
      ensureDir: () => Effect.void,
      moveAside: () => Effect.void,
      acquireLock: () => Effect.succeed(() => Effect.void),
      nowIso: () => Effect.succeed("2026-12-18T00:00:00.000Z"),
    });
    const symExit = await Effect.runPromiseExit(
      Effect.provide(
        Effect.gen(function* () {
          const store = yield* TodoStoreService;
          return yield* store.read("/mock/state/sym.json");
        }),
        symlinkLayer,
      ),
    );
    expect(Exit.isFailure(symExit)).toBe(true);
    if (Exit.isFailure(symExit)) {
      const err = Cause.findErrorOption(symExit.cause);
      expect(Option.isSome(err) && err.value._tag === "TodoListIoError" && err.value.reason === "symlink").toBe(true);
    }
  });

  test("Effect v4 gate/envelope/path schemas, todoFileForEffect, and parsePersistedTodoJsonEffect expose typed errors", () => {
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoPaneGateSchema)({ HERDR_ENV: "1", HERDR_PANE_ID: "wB:p2" }))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoPaneGateSchema)({ HERDR_ENV: "0", HERDR_PANE_ID: "wB:p2" }))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoSafePathSchema)("/work/ok"))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoSafePathSchema)("/work/bad\0"))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoPersistedEnvelopeSchema)({ version: 1, items: [] }))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TodoPersistedEnvelopeSchema)({ version: 2, items: [] }))).toBe(false);

    const badPathExit = Effect.runSyncExit(todoFileForEffect({ VULPINE_TODO_LIST_FILE: "bad\0path" }, "/work"));
    expect(Exit.isFailure(badPathExit)).toBe(true);
    if (Exit.isFailure(badPathExit)) {
      const err = Cause.findErrorOption(badPathExit.cause);
      expect(Option.isSome(err) && err.value instanceof TodoListIoError && err.value.reason === "invalid_path").toBe(true);
    }

    const okParsed = Effect.runSync(
      parsePersistedTodoJsonEffect(JSON.stringify({ version: 1, nextId: 2, items: [{ id: 1, text: "ship", status: "pending" }] })),
    );
    expect(okParsed).toEqual({ nextId: 2, items: [{ id: 1, text: "ship", status: "pending" }] });

    const badJsonExit = Effect.runSyncExit(parsePersistedTodoJsonEffect("{bad"));
    expect(Exit.isFailure(badJsonExit)).toBe(true);
    if (Exit.isFailure(badJsonExit)) {
      const err = Cause.findErrorOption(badJsonExit.cause);
      expect(Option.isSome(err) && err.value instanceof TodoListIoError && err.value.reason === "unreadable").toBe(true);
    }

    const badItemExit = Effect.runSyncExit(
      parsePersistedTodoJsonEffect(JSON.stringify({ version: 1, items: [{ id: 1, text: "x", status: "bogus" }] })),
    );
    expect(Exit.isFailure(badItemExit)).toBe(true);
    if (Exit.isFailure(badItemExit)) {
      const err = Cause.findErrorOption(badItemExit.cause);
      expect(Option.isSome(err) && err.value instanceof TodoStateError && err.value.code === "invalid_item").toBe(true);
    }
  });

  test("hardens prototype env, oversized JSON, NUL paths, non-regular locks, and non-finite row depths", async () => {
    expect(enabled(Object.create({ VULPINE_TODO_LIST: "1" }))).toBe(false);
    expect(enabled(Object.create({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p3" }))).toBe(false);

    const oversizedExit = Effect.runSyncExit(parsePersistedTodoJsonEffect(" ".repeat(MAX_TODO_FILE_BYTES + 1)));
    expect(Exit.isFailure(oversizedExit)).toBe(true);

    const nulLockExit = await Effect.runPromiseExit(
      Effect.provide(
        withTodoFileEffect("/mock/bad\0todo.json", () => "ok", false),
        makeTodoStoreLayer({
          read: () => Effect.succeed({ state: emptyState(), unreadable: false }),
          write: () => Effect.void,
          ensureDir: () => Effect.void,
          moveAside: () => Effect.void,
          acquireLock: () => Effect.succeed(() => Effect.void),
          nowIso: () => Effect.succeed("2026-12-22T00:00:00.000Z"),
        }),
      ),
    );
    expect(Exit.isFailure(nulLockExit)).toBe(true);
    if (Exit.isFailure(nulLockExit)) {
      const err = Cause.findErrorOption(nulLockExit.cause);
      expect(Option.isSome(err) && err.value instanceof TodoListIoError && err.value.reason === "invalid_path").toBe(true);
    }

    const dirLockFile = freshFile();
    await fs.mkdir(`${dirLockFile}.lock`, { recursive: true });
    await expect(mutateTodoFile(dirLockFile, () => "nope")).rejects.toThrow("non-regular todo lock file");

    expect(
      formatRows([
        { item: { id: 1, text: "neg", status: "pending" }, depth: -3 },
        { item: { id: 2, text: "nan", status: "pending" }, depth: Number.NaN },
      ]),
    ).toBe("- #1 neg\n- #2 nan");

    // Non-finite Date.now() fails closed with lock_busy instead of looping forever or deleting live locks.
    const busyFile = freshFile();
    await fs.mkdir(path.dirname(busyFile), { recursive: true });
    await fs.writeFile(`${busyFile}.lock`, "held", "utf8");
    const origDateNow = Date.now;
    Date.now = () => Number.NaN;
    try {
      await expect(mutateTodoFile(busyFile, () => "nope")).rejects.toThrow("todo list is busy");
      expect((await fs.lstat(`${busyFile}.lock`)).isFile()).toBe(true);
    } finally {
      Date.now = origDateNow;
      await fs.rm(`${busyFile}.lock`, { force: true });
    }
  });
});
