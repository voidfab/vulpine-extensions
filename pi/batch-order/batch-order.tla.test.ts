import { afterAll, describe, expect, test } from "bun:test";
import path from "node:path";
import type { ExtensionToolContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import { createBatchOrderQueue, wrapBatchTool } from "./index.ts";
import {
  abortWaiting,
  enterToolBody,
  finishRunning,
  noConflictingConcurrentRuns,
  noDependencyOverlap,
  onToolCall,
  releaseAll,
  resetQueue,
  startExecute,
  terminalCallsReleased,
} from "./batch-order.tla.ts";

const tempDirs: string[] = [];

afterAll(() => {
  for (const dir of tempDirs) removeFixture(dir);
});

interface Deferred {
  promise: Promise<void>;
  resolve: () => void;
}

function createDeferred(): Deferred {
  let resolveFn: () => void = () => {};
  const promise = new Promise<void>((resolve) => {
    resolveFn = resolve;
  });
  return { promise, resolve: resolveFn };
}

function assertAllBatchInvariants(): void {
  expect(noDependencyOverlap()).toBe(true);
  expect(noConflictingConcurrentRuns()).toBe(true);
  expect(terminalCallsReleased()).toBe(true);
}

describe("vulpine-batch-order TLA model parity and concurrency regressions", () => {
  test("exercises every batch-order.tla.ts action and invariant offline", () => {
    resetQueue();
    assertAllBatchInvariants();

    onToolCall(0, "write", "A");
    onToolCall(1, "read", "A");
    startExecute(0);
    enterToolBody(0);
    onToolCall(0, "read", "B");
    startExecute(1);
    enterToolBody(1);
    assertAllBatchInvariants();

    releaseAll();
    enterToolBody(1);
    assertAllBatchInvariants();

    finishRunning(0);
    assertAllBatchInvariants();
    resetQueue();

    onToolCall(0, "bash", "A");
    onToolCall(1, "write", "B");
    startExecute(0);
    startExecute(1);
    abortWaiting(1);
    enterToolBody(0);
    finishRunning(0);
    assertAllBatchInvariants();
    resetQueue();
  });

  test("duplicate onToolCall for an active id does not prematurely unblock conflicting followers", async () => {
    const dir = fixtureDir("vulpine-batch-dup-");
    tempDirs.push(dir);
    const queue = createBatchOrderQueue(dir);
    const schema = Type.Object({ path: Type.String() });
    const writeGate = createDeferred();
    let writeRunning = false;
    let readSawWriteRunning = false;
    let readRan = false;

    const writeTool = wrapBatchTool(
      {
        name: "write",
        label: "write",
        description: "mock write",
        parameters: schema,
        async execute() {
          writeRunning = true;
          await writeGate.promise;
          writeRunning = false;
          return { content: [{ type: "text", text: "w" }], details: undefined };
        },
      } satisfies ToolDefinition<typeof schema, unknown, unknown>,
      queue,
    );

    const readTool = wrapBatchTool(
      {
        name: "read",
        label: "read",
        description: "mock read",
        parameters: schema,
        async execute() {
          readRan = true;
          readSawWriteRunning = writeRunning;
          return { content: [{ type: "text", text: "r" }], details: undefined };
        },
      } satisfies ToolDefinition<typeof schema, unknown, unknown>,
      queue,
    );

    // SAFETY: minimal test context providing cwd for mock tools.
    const ctx = { cwd: dir } as ExtensionToolContext;
    const file = path.join(dir, "shared.txt");

    queue.onToolCall("c1", "write", { path: file }, dir);
    queue.onToolCall("c2", "read", { path: file }, dir);

    const pWrite = writeTool.execute("c1", { path: file }, undefined, undefined, ctx);
    const pRead = readTool.execute("c2", { path: file }, undefined, undefined, ctx);
    await Promise.resolve();
    await Promise.resolve();

    queue.onToolCall("c1", "write", { path: file }, dir);
    await Promise.resolve();
    await Promise.resolve();
    expect(readRan).toBe(false);

    writeGate.resolve();
    await Promise.all([pWrite, pRead]);
    expect(readRan).toBe(true);
    expect(readSawWriteRunning).toBe(false);
    expect(queue.pendingCount()).toBe(0);
  });

  test("releaseAll cancels waiting calls and preserves conflict barrier for in-flight tool bodies", async () => {
    const dir = fixtureDir("vulpine-batch-relall-");
    tempDirs.push(dir);
    const queue = createBatchOrderQueue(dir);
    const schema = Type.Object({ path: Type.String() });
    const gate = createDeferred();
    let c1Running = false;
    let c2Ran = false;
    let c3SawC1Running = false;
    let c3Ran = false;

    const makeTool = (name: string, fn: () => Promise<void>) =>
      wrapBatchTool(
        {
          name,
          label: name,
          description: name,
          parameters: schema,
          async execute() {
            await fn();
            return { content: [{ type: "text", text: "ok" }], details: undefined };
          },
        } satisfies ToolDefinition<typeof schema, unknown, unknown>,
        queue,
      );

    const writeTool = makeTool("write", async () => {
      c1Running = true;
      await gate.promise;
      c1Running = false;
    });
    const readTool = makeTool("read", async () => {
      c2Ran = true;
    });
    const nextWriteTool = makeTool("write", async () => {
      c3Ran = true;
      c3SawC1Running = c1Running;
    });

    // SAFETY: minimal test context providing cwd for mock tools.
    const ctx = { cwd: dir } as ExtensionToolContext;
    const file = path.join(dir, "target.txt");

    queue.onToolCall("c1", "write", { path: file }, dir);
    queue.onToolCall("c2", "read", { path: file }, dir);
    const p1 = writeTool.execute("c1", { path: file }, undefined, undefined, ctx);
    const p2 = readTool.execute("c2", { path: file }, undefined, undefined, ctx);
    await Promise.resolve();
    await Promise.resolve();
    expect(c1Running).toBe(true);

    queue.releaseAll();
    await expect(p2).rejects.toBeInstanceOf(Error);
    expect(c2Ran).toBe(false);

    queue.onToolCall("c3", "write", { path: file }, dir);
    const p3 = nextWriteTool.execute("c3", { path: file }, undefined, undefined, ctx);
    await Promise.resolve();
    await Promise.resolve();
    expect(c3Ran).toBe(false);

    gate.resolve();
    await Promise.all([p1, p3]);
    expect(c3Ran).toBe(true);
    expect(c3SawC1Running).toBe(false);
    expect(queue.pendingCount()).toBe(0);
  });

  test("releaseAll cancels a queued tool with zero deps before its body runs", async () => {
    const dir = fixtureDir("vulpine-batch-zero-dep-");
    tempDirs.push(dir);
    const queue = createBatchOrderQueue(dir);
    const schema = Type.Object({ path: Type.String() });
    let ran = false;

    const readTool = wrapBatchTool(
      {
        name: "read",
        label: "read",
        description: "read",
        parameters: schema,
        async execute() {
          ran = true;
          return { content: [{ type: "text", text: "ok" }], details: undefined };
        },
      } satisfies ToolDefinition<typeof schema, unknown, unknown>,
      queue,
    );

    // SAFETY: minimal test context providing cwd for mock tools.
    const ctx = { cwd: dir } as ExtensionToolContext;
    const file = path.join(dir, "a.txt");

    queue.onToolCall("z1", "read", { path: file }, dir);
    const p1 = readTool.execute("z1", { path: file }, undefined, undefined, ctx);
    queue.releaseAll();
    await expect(p1).rejects.toBeInstanceOf(Error);
    expect(ran).toBe(false);
    expect(queue.pendingCount()).toBe(0);
  });
});
