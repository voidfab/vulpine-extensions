import { afterAll, describe, expect, test } from "bun:test";
import { promises as fs } from "node:fs";
import path from "node:path";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import { mutateTodoFile, readTodoFile } from "./index.ts";
import {
  addTodo,
  applyTodoBatch,
  emptyState,
  MAX_BATCH_OPERATIONS,
  MAX_TODO_ITEMS,
  type TodoMutation,
  type TodoState,
} from "./todo-state.ts";
import {
  addChild,
  addRoot,
  atomicRollbackAndLockSafety,
  clearCompletedItems,
  execAtomicBatch,
  execBatchOverflow,
  hierarchyAcyclicAndValid,
  itemCountAndIdsValid,
  moveItem,
  mutateFile,
  mutateItem,
  resetTodoModel,
} from "./todo-state.tla.ts";

const tempDirs: string[] = [];

function makeTempDir(prefix: string): string {
  const dir = fixtureDir(prefix);
  tempDirs.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of tempDirs) removeFixture(dir);
});

function assertAllTodoInvariants(): void {
  expect(itemCountAndIdsValid()).toBe(true);
  expect(hierarchyAcyclicAndValid()).toBe(true);
  expect(atomicRollbackAndLockSafety()).toBe(true);
}

describe("vulpine-todo-list todo-state TLA model parity and rollback regressions", () => {
  test("exercises every todo-state.tla.ts action and invariant offline", () => {
    resetTodoModel();
    assertAllTodoInvariants();

    addRoot();
    addChild(0);
    assertAllTodoInvariants();

    mutateItem("start", 1);
    mutateItem("complete", 0);
    mutateItem("reopen", 1);
    moveItem(1, 0);
    assertAllTodoInvariants();

    execAtomicBatch("add_root", 0, "invalid");
    execAtomicBatch("add_child", 0, "move_self");
    execAtomicBatch("complete", 0, "clear_completed");
    execAtomicBatch("add_root", 0, "add_root");
    execAtomicBatch("remove", 0, "add_root");
    execBatchOverflow();
    clearCompletedItems();
    assertAllTodoInvariants();

    mutateFile(true, false);
    mutateFile(false, false);
    mutateFile(true, true);
    assertAllTodoInvariants();

    resetTodoModel();
    assertAllTodoInvariants();
  });

  test("applyTodoBatch rolls back all mutations and nextId on mid-batch failure and enforces item/batch caps", () => {
    const state = emptyState();
    addTodo(state, "root");
    addTodo(state, "child", 1);
    const snapshot = structuredClone(state);

    // Mid-batch failure after add + complete + clear_completed must leave state & nextId untouched
    expect(() =>
      applyTodoBatch(state, [
        { action: "add", text: "temp" },
        { action: "complete", id: 1 },
        { action: "clear_completed" },
        { action: "move", id: 999 },
      ]),
    ).toThrow(/No changes applied/);
    expect(state).toEqual(snapshot);

    // Cycle move failure in batch rolls back earlier ops
    expect(() =>
      applyTodoBatch(state, [
        { action: "update", id: 1, text: "mutated" },
        { action: "move", id: 1, parentId: 2 },
      ]),
    ).toThrow(/Cannot move a todo under itself or its descendant/);
    expect(state).toEqual(snapshot);

    // Overflowing MAX_BATCH_OPERATIONS fails without mutating
    const tooMany: TodoMutation[] = Array.from({ length: MAX_BATCH_OPERATIONS + 1 }, (_, i) => ({
      action: "add",
      text: `item-${i}`,
    }));
    expect(() => applyTodoBatch(state, tooMany)).toThrow(/Batch cannot exceed/);
    expect(state).toEqual(snapshot);

    // At MAX_TODO_ITEMS, remove + add in one atomic batch succeeds; pure add fails and rolls back
    const full: TodoState = {
      items: Array.from({ length: MAX_TODO_ITEMS }, (_, i) => ({
        id: i + 1,
        text: `item-${i + 1}`,
        status: "pending",
      })),
      nextId: MAX_TODO_ITEMS + 1,
    };
    expect(() => applyTodoBatch(full, [{ action: "add", text: "overflow" }])).toThrow(/limit reached/);
    expect(full.items).toHaveLength(MAX_TODO_ITEMS);
    expect(full.nextId).toBe(MAX_TODO_ITEMS + 1);

    const msgs = applyTodoBatch(full, [
      { action: "remove", id: 1 },
      { action: "add", text: "replacement" },
    ]);
    expect(msgs).toHaveLength(2);
    expect(full.items).toHaveLength(MAX_TODO_ITEMS);
    expect(full.nextId).toBe(MAX_TODO_ITEMS + 2);
  });

  test("addTodo never allocates duplicate IDs even if state.nextId is stale", () => {
    const state: TodoState = {
      items: [
        { id: 1, text: "first", status: "pending" },
        { id: 5, text: "fifth", status: "pending" },
      ],
      nextId: 1,
    };
    const added = addTodo(state, "sixth");
    expect(added.id).toBe(6);
    expect(state.nextId).toBe(7);
    expect(new Set(state.items.map((item) => item.id)).size).toBe(3);
  });

  test("mutateTodoFile refuses to persist corrupt state mutations and leaves disk and lock clean", async () => {
    const dir = makeTempDir("vulpine-todo-mutate-");
    const file = path.join(dir, "todo.json");

    await mutateTodoFile(file, (state) => {
      addTodo(state, "valid item");
      return "ok";
    });
    const beforeDisk = await fs.readFile(file, "utf8");

    // Mutator introducing a parent cycle must fail closed without overwriting disk
    await expect(
      mutateTodoFile(file, (state) => {
        state.items.push({ id: 2, text: "cyc", status: "pending", parentId: 1 });
        state.items[0]!.parentId = 2;
        return "corrupt";
      }),
    ).rejects.toThrow(/cycle/);
    expect(await fs.readFile(file, "utf8")).toBe(beforeDisk);

    // Mutator exceeding MAX_TODO_ITEMS must fail closed without overwriting disk
    await expect(
      mutateTodoFile(file, (state) => {
        for (let i = 2; i <= MAX_TODO_ITEMS + 1; i += 1) {
          state.items.push({ id: i, text: `extra-${i}`, status: "pending" });
        }
        state.nextId = MAX_TODO_ITEMS + 2;
        return "overflow";
      }),
    ).rejects.toThrow(/limit exceeded/);
    expect(await fs.readFile(file, "utf8")).toBe(beforeDisk);

    // Subsequent valid read & mutation succeed (lock was released cleanly)
    const read = await readTodoFile(file);
    expect(read.unreadable).toBe(false);
    expect(read.state.items).toHaveLength(1);
    expect(read.state.items[0]!.text).toBe("valid item");
  });
});
