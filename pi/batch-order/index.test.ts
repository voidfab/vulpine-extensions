import { afterAll, describe, expect, test } from "bun:test";
import * as Cause from "effect/Cause";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { crc32, deflateSync } from "node:zlib";
import type {
  ExtensionContext,
  ExtensionToolContext,
  ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { fixtureDir, removeFixture } from "../testkit/process-runner.ts";
import vulpineBatchOrder, {
  BatchOrderError,
  BatchOrderService,
  ToolCallIdSchema,
  TrackedToolNameSchema,
  batchOrderServiceLive,
  conflicts,
  createBatchOrderQueue,
  enabled,
  extractToolPath,
  installBatchOrderEffect,
  makeBatchOrderEnvLayer,
  normalizeToolPath,
  normalizeToolPathEffect,
  validateToolCallIdEffect,
  waitFor,
  waitForDepsEffect,
  type BatchOrderApi,
} from "./index.ts";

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

type AnyHandler = (event: any, ctx: ExtensionContext) => void | Promise<void>;

function createFakePi() {
  const tools = new Map<string, ToolDefinition<any, any, any>>();
  const handlers = new Map<string, AnyHandler[]>();
  const api: BatchOrderApi = {
    registerTool(tool) {
      tools.set(tool.name, tool);
    },
    on(event: string, handler: AnyHandler) {
      handlers.set(event, [...(handlers.get(event) ?? []), handler]);
    },
  };
  return { api, tools, handlers };
}

function makeToolCtx(cwd: string): ExtensionToolContext {
  // SAFETY: minimal test context providing cwd required by batch-order and built-in tools.
  return { cwd } as ExtensionToolContext;
}

function firstText(content: ReadonlyArray<{ type: string; text?: string }>): string {
  const part = content[0];
  return part && "text" in part && typeof part.text === "string" ? part.text : "";
}

/** A one-pixel-high grayscale PNG. */
function widePng(width: number): Buffer {
  const chunk = (type: string, data: Buffer): Buffer => {
    const body = Buffer.concat([Buffer.from(type, "latin1"), data]);
    const out = Buffer.alloc(body.length + 8);
    out.writeUInt32BE(data.length, 0);
    body.copy(out, 4);
    out.writeUInt32BE(crc32(body), body.length + 4);
    return out;
  };
  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(1, 4);
  header[8] = 8;
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", header),
    chunk("IDAT", deflateSync(Buffer.alloc(width + 1))),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

const tempRoots: string[] = [];
function makeTempDir(prefix: string): string {
  const dir = fixtureDir(prefix);
  tempRoots.push(dir);
  return dir;
}

afterAll(() => {
  for (const dir of tempRoots) {
    removeFixture(dir);
  }
});

describe("enabled gate and path normalization", () => {
  test("loads only inside a herdr pane", () => {
    expect(enabled({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p3" })).toBe(true);
    expect(enabled({ HERDR_ENV: "1", HERDR_PANE_ID: "wB:p12" })).toBe(true);
    expect(enabled({ HERDR_ENV: "1" })).toBe(false);
    expect(enabled({ HERDR_PANE_ID: "w1:p3" })).toBe(false);
    expect(enabled({})).toBe(false);

    const disabledPi = createFakePi();
    vulpineBatchOrder(disabledPi.api, {});
    expect(disabledPi.tools.size).toBe(0);
    expect(disabledPi.handlers.size).toBe(0);
  });

  test("normalizes @-prefixed, relative, and tilde paths consistently", () => {
    const cwd = makeTempDir("vulpine-batch-norm-");
    const home = path.join(cwd, "home");
    expect(normalizeToolPath("foo.ts", cwd, home)).toBe(path.join(cwd, "foo.ts"));
    expect(normalizeToolPath("./foo.ts", cwd, home)).toBe(path.join(cwd, "foo.ts"));
    expect(normalizeToolPath("@foo.ts", cwd, home)).toBe(path.join(cwd, "foo.ts"));
    expect(normalizeToolPath("~/notes.md", cwd, home)).toBe(path.join(home, "notes.md"));
    expect(normalizeToolPath("   ", cwd, home)).toBeNull();
    expect(normalizeToolPath(undefined, cwd, home)).toBeNull();
  });
});

describe("conflicts table", () => {
  const cwd = makeTempDir("vulpine-batch-conflicts-");
  const fileA = path.join(cwd, "a.ts");
  const fileB = path.join(cwd, "b.ts");

  test("enforces read/write/edit/bash ordering rules", () => {
    expect(conflicts({ toolName: "read", path: fileA }, { toolName: "read", path: fileA })).toBe(false);
    expect(conflicts({ toolName: "read", path: fileA }, { toolName: "read", path: fileB })).toBe(false);

    expect(conflicts({ toolName: "write", path: fileA }, { toolName: "read", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "edit", path: fileA }, { toolName: "read", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "write", path: fileA }, { toolName: "read", path: fileB })).toBe(false);

    expect(conflicts({ toolName: "read", path: fileA }, { toolName: "write", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "read", path: fileA }, { toolName: "edit", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "write", path: fileA }, { toolName: "edit", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "edit", path: fileA }, { toolName: "write", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "edit", path: fileA }, { toolName: "edit", path: fileB })).toBe(false);

    expect(conflicts({ toolName: "read", path: fileA }, { toolName: "bash" })).toBe(false);
    expect(conflicts({ toolName: "write", path: fileA }, { toolName: "bash" })).toBe(true);
    expect(conflicts({ toolName: "edit", path: fileA }, { toolName: "bash" })).toBe(true);
    expect(conflicts({ toolName: "bash" }, { toolName: "bash" })).toBe(true);

    expect(conflicts({ toolName: "bash" }, { toolName: "read", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "bash" }, { toolName: "write", path: fileA })).toBe(true);
    expect(conflicts({ toolName: "bash" }, { toolName: "edit", path: fileA })).toBe(true);

    expect(conflicts({ toolName: "grep", path: fileA }, { toolName: "write", path: fileA })).toBe(false);
    expect(conflicts({ toolName: "write", path: null }, { toolName: "read", path: fileA })).toBe(false);
  });
});

describe("waitFor and dependency queue", () => {
  test("waitFor returns when deps resolve and rejects immediately or mid-wait on abort", async () => {
    const dep = createDeferred();
    let finished = false;
    const waiting = waitFor([dep.promise]).then(() => {
      finished = true;
    });
    await Promise.resolve();
    expect(finished).toBe(false);
    dep.resolve();
    await waiting;
    expect(finished).toBe(true);

    const preAborted = new AbortController();
    preAborted.abort();
    await expect(waitFor([], preAborted.signal)).rejects.toBeInstanceOf(Error);

    const slowDep = createDeferred();
    const controller = new AbortController();
    const abortedWait = waitFor([slowDep.promise], controller.signal);
    controller.abort();
    await expect(abortedWait).rejects.toBeInstanceOf(Error);
    slowDep.resolve();
  });

  test("orders conflicting calls in a batch while allowing parallel reads and different paths", async () => {
    const workDir = makeTempDir("vulpine-batch-order-");
    const targetFile = path.join(workDir, "target.txt");
    const otherFile = path.join(workDir, "other.txt");
    writeFileSync(targetFile, "initial\n", "utf8");
    writeFileSync(otherFile, "other\n", "utf8");

    const editGate = createDeferred();
    const started: string[] = [];
    const schema = Type.Object({ path: Type.String(), content: Type.Optional(Type.String()) });

    const editDef: ToolDefinition<typeof schema, unknown, unknown> = {
      name: "edit",
      label: "edit",
      description: "mock edit",
      parameters: schema,
      async execute(_id, params) {
        started.push(`edit:${path.basename(params.path)}`);
        await editGate.promise;
        writeFileSync(params.path, "edited\n", "utf8");
        return { content: [{ type: "text", text: "ok" }], details: undefined };
      },
    };
    const readDef: ToolDefinition<typeof schema, unknown, unknown> = {
      name: "read",
      label: "read",
      description: "mock read",
      parameters: schema,
      async execute(_id, params) {
        started.push(`read:${path.basename(params.path)}`);
        return { content: [{ type: "text", text: readFileSync(params.path, "utf8") }], details: undefined };
      },
    };
    const writeDef: ToolDefinition<typeof schema, unknown, unknown> = {
      name: "write",
      label: "write",
      description: "mock write",
      parameters: schema,
      async execute(_id, params) {
        started.push(`write:${path.basename(params.path)}`);
        return { content: [{ type: "text", text: "ok" }], details: undefined };
      },
    };
    const bashSchema = Type.Object({ command: Type.String() });
    const bashDef: ToolDefinition<typeof bashSchema, unknown, unknown> = {
      name: "bash",
      label: "bash",
      description: "mock bash",
      parameters: bashSchema,
      async execute() {
        started.push("bash");
        return { content: [{ type: "text", text: "ok" }], details: undefined };
      },
    };

    const fake = createFakePi();
    vulpineBatchOrder(
      fake.api,
      { HERDR_ENV: "1", HERDR_PANE_ID: "w1:p2" },
      { cwd: workDir, tools: { read: readDef, write: writeDef, edit: editDef, bash: bashDef } },
    );
    expect([...fake.tools.keys()].sort()).toEqual(["bash", "edit", "read", "write"]);

    const ctx = makeToolCtx(workDir);
    const fireToolCall = async (toolCallId: string, toolName: string, input: { path?: string; command?: string }) => {
      for (const h of fake.handlers.get("tool_call") ?? []) {
        await h({ type: "tool_call", toolCallId, toolName, input }, ctx);
      }
    };

    await fireToolCall("c1", "edit", { path: "target.txt" });
    await fireToolCall("c2", "read", { path: "./target.txt" });
    await fireToolCall("c3", "read", { path: "other.txt" });
    await fireToolCall("c4", "read", { path: "other.txt" });
    await fireToolCall("c5", "bash", { command: "echo done" });

    const pEdit = fake.tools.get("edit")!.execute("c1", { path: targetFile }, undefined, undefined, ctx);
    const pReadTarget = fake.tools.get("read")!.execute("c2", { path: targetFile }, undefined, undefined, ctx);
    const pReadOther1 = fake.tools.get("read")!.execute("c3", { path: otherFile }, undefined, undefined, ctx);
    const pReadOther2 = fake.tools.get("read")!.execute("c4", { path: otherFile }, undefined, undefined, ctx);
    const pBash = fake.tools.get("bash")!.execute("c5", { command: "echo done" }, undefined, undefined, ctx);

    await Promise.resolve();
    await Promise.resolve();

    expect(started).toContain("edit:target.txt");
    expect(started).toContain("read:other.txt");
    expect(started).not.toContain("read:target.txt");
    expect(started).not.toContain("bash");

    editGate.resolve();
    const [, readTargetResult] = await Promise.all([pEdit, pReadTarget, pReadOther1, pReadOther2, pBash]);
    expect(firstText(readTargetResult.content)).toBe("edited\n");
    expect(started.indexOf("edit:target.txt")).toBeLessThan(started.indexOf("read:target.txt"));
    expect(started.indexOf("edit:target.txt")).toBeLessThan(started.indexOf("bash"));
  });

  test("tool_execution_end and failing executions release downstream waiters", async () => {
    const queue = createBatchOrderQueue();
    const workDir = makeTempDir("vulpine-batch-release-");

    queue.onToolCall("b1", "write", { path: "a.ts" }, workDir);
    queue.onToolCall("b2", "read", { path: "a.ts" }, workDir);
    const deps = queue.takeDeps("b2");
    expect(deps.length).toBe(1);

    let released = false;
    const waitPromise = waitFor(deps).then(() => {
      released = true;
    });
    await Promise.resolve();
    expect(released).toBe(false);

    queue.release("b1");
    await waitPromise;
    expect(released).toBe(true);
    queue.release("b2");
    expect(queue.pendingCount()).toBe(0);

    // Real built-in tools integration: write -> edit -> read in one parallel batch
    const fake = createFakePi();
    vulpineBatchOrder(fake.api, { HERDR_ENV: "1", HERDR_PANE_ID: "w1:p5" }, { cwd: workDir });
    const ctx = makeToolCtx(workDir);
    for (const call of [
      { id: "r1", name: "write", input: { path: "seq.txt", content: "alpha\n" } },
      { id: "r2", name: "edit", input: { path: "seq.txt", edits: [{ oldText: "alpha", newText: "beta" }] } },
      { id: "r3", name: "read", input: { path: "seq.txt" } },
    ]) {
      for (const h of fake.handlers.get("tool_call") ?? []) {
        await h({ type: "tool_call", toolCallId: call.id, toolName: call.name, input: call.input }, ctx);
      }
    }
    const pWrite = fake.tools
      .get("write")!
      .execute("r1", { path: "seq.txt", content: "alpha\n" }, undefined, undefined, ctx);
    const pEdit = fake.tools
      .get("edit")!
      .execute("r2", { path: "seq.txt", edits: [{ oldText: "alpha", newText: "beta" }] }, undefined, undefined, ctx);
    const pRead = fake.tools.get("read")!.execute("r3", { path: "seq.txt" }, undefined, undefined, ctx);
    const [, , readRes] = await Promise.all([pWrite, pEdit, pRead]);
    expect(firstText(readRes.content)).toBe("beta\n");

    for (const h of fake.handlers.get("agent_end") ?? []) {
      await h({ type: "agent_end", messages: [] }, ctx);
    }
  });

  test("bash and read keep Pi's own settings: the shell, the command prefix and the image resize", async () => {
    const workDir = makeTempDir("batch-order-settings-");
    const shell = path.join(workDir, "own-shell");
    writeFileSync(shell, '#!/bin/sh\nprintf "own shell ran: %s" "$2"\n', { mode: 0o755 });
    // 2400 pixels wide, over the width Pi resizes to.
    const png = widePng(2400);
    writeFileSync(path.join(workDir, "wide.png"), png);

    const fake = createFakePi();
    let loaded = false;
    fake.api.getSettings = () => {
      if (!loaded) throw new Error("Extension runtime not initialized");
      return { shellPath: shell, shellCommandPrefix: "set -e", images: { autoResize: false } };
    };
    vulpineBatchOrder(fake.api, { HERDR_ENV: "1", HERDR_PANE_ID: "w1:p5" }, { cwd: workDir });
    loaded = true;

    // Pi's bash reads the session's id and file from the context.
    const ctx: ExtensionToolContext = Object.assign(makeToolCtx(workDir), {
      sessionManager: { getSessionId: () => "s", getSessionFile: () => undefined },
    });
    const ran = await fake.tools.get("bash")!.execute("s1", { command: "true" }, undefined, undefined, ctx);
    expect(firstText(ran.content)).toBe("own shell ran: set -e\ntrue");
    const seen = await fake.tools.get("read")!.execute("s2", { path: "wide.png" }, undefined, undefined, ctx);
    const image = seen.content.find((part: { type: string }) => part.type === "image");
    expect(image && "data" in image ? image.data : "").toBe(png.toString("base64"));
  });

  test("Effect layers: waitForDepsEffect and installBatchOrderEffect enforce typed abort and env isolation", async () => {
    const controller = new AbortController();
    const pending = createDeferred();
    const waitPromise = Effect.runPromiseExit(waitForDepsEffect([pending.promise], controller.signal));
    controller.abort();
    const exit = await waitPromise;
    pending.resolve();
    expect(Exit.isFailure(exit)).toBe(true);
    if (Exit.isFailure(exit)) {
      const err = Cause.findErrorOption(exit.cause);
      expect(Option.isSome(err)).toBe(true);
      if (Option.isSome(err)) {
        expect(err.value).toBeInstanceOf(BatchOrderError);
        expect(err.value.reason).toBe("aborted");
      }
    }

    const fakeDisabled = createFakePi();
    const disabledLayer = Layer.provideMerge(
      batchOrderServiceLive,
      makeBatchOrderEnvLayer({ env: () => ({}), cwd: () => "/mock/work", homeDir: () => "/mock/home" }),
    );
    Effect.runSync(Effect.provide(installBatchOrderEffect(fakeDisabled.api), disabledLayer));
    expect(fakeDisabled.tools.size).toBe(0);
    expect(fakeDisabled.handlers.size).toBe(0);
  });

  test("Effect v4 schemas, typed path/call-id errors, and BatchOrderService.waitForDeps layer injection", async () => {
    expect(Result.isSuccess(Schema.decodeUnknownResult(TrackedToolNameSchema)("edit"))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(TrackedToolNameSchema)("grep"))).toBe(false);
    expect(Result.isSuccess(Schema.decodeUnknownResult(ToolCallIdSchema)("c1"))).toBe(true);
    expect(Result.isSuccess(Schema.decodeUnknownResult(ToolCallIdSchema)("c1\0"))).toBe(false);

    const badPathExit = Effect.runSyncExit(normalizeToolPathEffect("bad\0path", "/mock/work", "/mock/home"));
    expect(Exit.isFailure(badPathExit)).toBe(true);
    if (Exit.isFailure(badPathExit)) {
      const err = Cause.findErrorOption(badPathExit.cause);
      expect(Option.isSome(err) && err.value instanceof BatchOrderError && err.value.reason === "invalid_path").toBe(true);
    }

    const badIdExit = Effect.runSyncExit(validateToolCallIdEffect(""));
    expect(Exit.isFailure(badIdExit)).toBe(true);
    if (Exit.isFailure(badIdExit)) {
      const err = Cause.findErrorOption(badIdExit.cause);
      expect(Option.isSome(err) && err.value instanceof BatchOrderError && err.value.reason === "invalid_call_id").toBe(true);
    }

    let waited = 0;
    const schema = Type.Object({ path: Type.String() });
    const mockRead: ToolDefinition<typeof schema, unknown, unknown> = {
      name: "read",
      label: "read",
      description: "mock read",
      parameters: schema,
      async execute() {
        return { content: [{ type: "text", text: "ok" }], details: undefined };
      },
    };
    const fake = createFakePi();
    const customLayer = Layer.merge(
      makeBatchOrderEnvLayer({
        env: () => ({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p9" }),
        cwd: () => "/mock/work",
        homeDir: () => "/mock/home",
      }),
      Layer.succeed(BatchOrderService, {
        queue: createBatchOrderQueue("/mock/home"),
        waitForDeps: (deps, signal) => {
          waited += 1;
          return waitForDepsEffect(deps, signal);
        },
      }),
    );
    Effect.runSync(Effect.provide(installBatchOrderEffect(fake.api, { tools: { read: mockRead } }), customLayer));
    await fake.tools.get("read")!.execute("id-1", { path: "a.ts" }, undefined, undefined, makeToolCtx("/mock/work"));
    expect(waited).toBe(1);
  });

  test("hardens prototype env/input, NUL homeDir isolation, and synchronous abort during empty-dep scheduling", async () => {
    const workDir = makeTempDir("vulpine-batch-hard-");
    expect(enabled(Object.create({ HERDR_ENV: "1", HERDR_PANE_ID: "w1:p3" }))).toBe(false);

    expect(normalizeToolPath("a.ts", workDir, "/bad\0home")).toBe(path.join(workDir, "a.ts"));
    expect(normalizeToolPath("~/a.ts", workDir, "/bad\0home")).toBeNull();

    const inheritedInput = Object.create({ path: "spoof.ts" });
    expect(extractToolPath("read", inheritedInput, workDir)).toBeNull();
    expect(extractToolPath("read", { path: undefined, file_path: "real.ts" }, workDir)).toBe(path.join(workDir, "real.ts"));

    let ran = false;
    const schema = Type.Object({ path: Type.String() });
    const mockRead: ToolDefinition<typeof schema, unknown, unknown> = {
      name: "read",
      label: "read",
      description: "mock read",
      parameters: schema,
      async execute() {
        ran = true;
        return { content: [{ type: "text", text: "ok" }], details: undefined };
      },
    };
    const fake = createFakePi();
    vulpineBatchOrder(fake.api, { HERDR_ENV: "1", HERDR_PANE_ID: "w1:p7" }, { cwd: workDir, tools: { read: mockRead } });
    const ac = new AbortController();
    const pending = fake.tools.get("read")!.execute("sync-abort-1", { path: "a.ts" }, ac.signal, undefined, makeToolCtx(workDir));
    ac.abort();
    await expect(pending).rejects.toThrow("Operation aborted");
    expect(ran).toBe(false);
  });
});
