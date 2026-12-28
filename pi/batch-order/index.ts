// batch-order: Pi runs the tool calls of one assistant message at the same time. This extension wraps `read`, `write`,
// `edit` and `bash` so that a call waits for the earlier calls of the batch it conflicts with; the rest still run in
// parallel.
//
// The dependency map and the conflict table are ported from pi-batch-order (MIT, see LICENSE-pi-batch-order).

import * as Cause from "effect/Cause";
import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import os from "node:os";
import path from "node:path";
import {
  createBashToolDefinition,
  createEditToolDefinition,
  createReadToolDefinition,
  createWriteToolDefinition,
  SettingsManager,
  type AgentEndEvent,
  type ExtensionAPI,
  type ExtensionContext,
  type ToolCallEvent,
  type ToolDefinition,
  type ToolExecutionEndEvent,
} from "@earendil-works/pi-coding-agent";
import type { TSchema } from "typebox";

export const HERDR_PANE_ID_RE = /^w[0-9A-Za-z]{1,12}:p[0-9A-Za-z]{1,24}$/;

export type TrackedToolName = "read" | "write" | "edit" | "bash";
export const TRACKED_TOOLS: ReadonlySet<string> = new Set<TrackedToolName>(["read", "write", "edit", "bash"]);
export const MAX_ACTIVE_CALLS = 1024;

export interface ToolCallDescriptor {
  toolName: string;
  path?: string | null;
}

export interface BatchOrderApi {
  registerTool: ExtensionAPI["registerTool"];
  /** The effective settings. Pi refuses the call while it loads extensions, so it is read when a tool runs. */
  getSettings?: ExtensionAPI["getSettings"];
  on(event: "tool_call", handler: (event: ToolCallEvent, ctx: ExtensionContext) => void | Promise<void>): unknown;
  on(
    event: "tool_execution_end",
    handler: (event: ToolExecutionEndEvent, ctx: ExtensionContext) => void | Promise<void>,
  ): unknown;
  on(event: "agent_end", handler: (event: AgentEndEvent, ctx: ExtensionContext) => void | Promise<void>): unknown;
}

export interface BatchOrderOptions {
  cwd?: string;
  homeDir?: string;
  tools?: Partial<Record<TrackedToolName, ToolDefinition<any, any, any>>>;
}

interface Deferred {
  promise: Promise<void>;
  resolve: () => void;
}

interface ActiveEntry {
  node: ToolCallDescriptor;
  deferred: Deferred;
}

export interface BatchOrderQueue {
  onToolCall(toolCallId: string, toolName: string, input: unknown, cwd: string): void;
  takeDeps(toolCallId: string): Promise<void>[];
  release(toolCallId: string): void;
  releaseAll(): void;
  pendingCount(): number;
}

export class BatchOrderError extends Data.TaggedError("BatchOrderError")<{
  readonly reason: "aborted" | "invalid_path" | "invalid_call_id";
  readonly message: string;
}> {}

export interface BatchOrderEnvShape {
  readonly env: () => NodeJS.ProcessEnv;
  readonly cwd: () => string;
  readonly homeDir: () => string;
}

export class BatchOrderEnv extends Context.Service<BatchOrderEnv, BatchOrderEnvShape>()(
  "vulpine/vulpine-batch-order/BatchOrderEnv",
) {}

export interface BatchOrderServiceShape {
  readonly queue: BatchOrderQueue;
  readonly waitForDeps: (deps: readonly Promise<void>[], signal?: AbortSignal) => Effect.Effect<void, BatchOrderError>;
}

export class BatchOrderService extends Context.Service<BatchOrderService, BatchOrderServiceShape>()(
  "vulpine/vulpine-batch-order/BatchOrderService",
) {}

const SafePathSegmentSchema = Schema.String.check(Schema.makeFilter((s) => !s.includes("\0")));
const decodeSafePathSegment = Schema.decodeUnknownResult(SafePathSegmentSchema);

export const TrackedToolNameSchema = Schema.Literals(["read", "write", "edit", "bash"]);
const decodeTrackedToolName = Schema.decodeUnknownResult(TrackedToolNameSchema);

export const ToolCallIdSchema = Schema.String.check(Schema.makeFilter((s) => s.length > 0 && !s.includes("\0")));
const decodeToolCallId = Schema.decodeUnknownResult(ToolCallIdSchema);

const BatchPaneGateSchema = Schema.Struct({
  HERDR_ENV: Schema.Literal("1"),
  HERDR_PANE_ID: Schema.String.check(Schema.makeFilter((s) => HERDR_PANE_ID_RE.test(s))),
});
const decodeBatchPaneGate = Schema.decodeUnknownResult(BatchPaneGateSchema);

export function makeBatchOrderEnvLayer(impl: BatchOrderEnvShape): Layer.Layer<BatchOrderEnv> {
  return Layer.succeed(BatchOrderEnv, impl);
}

export function batchOrderEnvLive(
  env: NodeJS.ProcessEnv = process.env,
  options?: BatchOrderOptions,
): Layer.Layer<BatchOrderEnv> {
  return makeBatchOrderEnvLayer({
    env: () => env,
    cwd: () => options?.cwd ?? process.cwd(),
    homeDir: () => options?.homeDir ?? os.homedir(),
  });
}

function ownProp(obj: object, key: string): unknown {
  return Object.hasOwn(obj, key) ? Reflect.get(obj, key) : undefined;
}

export function enabled(env: NodeJS.ProcessEnv = process.env): boolean {
  if (!env || typeof env !== "object") return false;
  return Result.isSuccess(
    decodeBatchPaneGate({
      HERDR_ENV: ownProp(env, "HERDR_ENV"),
      HERDR_PANE_ID: ownProp(env, "HERDR_PANE_ID"),
    }),
  );
}

function isFileWrite(toolName: string): boolean {
  return toolName === "write" || toolName === "edit";
}

function isFileTool(toolName: string): boolean {
  return toolName === "read" || isFileWrite(toolName);
}

export function validateToolCallIdEffect(toolCallId: unknown): Effect.Effect<string, BatchOrderError> {
  const decoded = decodeToolCallId(toolCallId);
  if (Result.isFailure(decoded)) {
    return Effect.fail(new BatchOrderError({ reason: "invalid_call_id", message: "toolCallId must be a non-empty string without NUL bytes" }));
  }
  return Effect.succeed(decoded.success);
}

export function normalizeToolPathEffect(
  rawPath: unknown,
  cwd: string,
  homeDir: string = os.homedir(),
): Effect.Effect<string, BatchOrderError> {
  const safeRaw = decodeSafePathSegment(rawPath);
  const safeCwd = decodeSafePathSegment(cwd);
  if (Result.isFailure(safeRaw) || Result.isFailure(safeCwd)) {
    return Effect.fail(new BatchOrderError({ reason: "invalid_path", message: "path segments must be strings without NUL bytes" }));
  }
  let cleaned = safeRaw.success.trim();
  if (!cleaned) {
    return Effect.fail(new BatchOrderError({ reason: "invalid_path", message: "path must not be empty" }));
  }
  if (cleaned.startsWith("@")) cleaned = cleaned.slice(1).trim();
  if (!cleaned) {
    return Effect.fail(new BatchOrderError({ reason: "invalid_path", message: "path must not be empty" }));
  }
  if (cleaned === "~" || cleaned.startsWith("~/")) {
    const safeHome = decodeSafePathSegment(homeDir);
    if (Result.isFailure(safeHome) || !safeHome.success.trim()) {
      return Effect.fail(new BatchOrderError({ reason: "invalid_path", message: "path segments must be strings without NUL bytes" }));
    }
    if (cleaned === "~") return Effect.succeed(path.resolve(safeHome.success));
    cleaned = path.join(safeHome.success, cleaned.slice(2));
  }
  return Effect.succeed(path.resolve(safeCwd.success, cleaned));
}

export function normalizeToolPath(rawPath: unknown, cwd: string, homeDir: string = os.homedir()): string | null {
  const exit = Effect.runSyncExit(normalizeToolPathEffect(rawPath, cwd, homeDir));
  return Exit.isSuccess(exit) ? exit.value : null;
}

export function extractToolPath(
  toolName: string,
  input: unknown,
  cwd: string,
  homeDir: string = os.homedir(),
): string | null {
  if (!isFileTool(toolName)) return null;
  if (typeof input !== "object" || input === null || Array.isArray(input)) return null;
  for (const key of ["path", "file_path", "filePath"]) {
    if (Object.hasOwn(input, key)) {
      const value = Reflect.get(input, key);
      if (value !== undefined) return normalizeToolPath(value, cwd, homeDir);
    }
  }
  return null;
}

export function conflicts(earlier: ToolCallDescriptor, later: ToolCallDescriptor): boolean {
  if (earlier.toolName === "bash") return later.toolName === "bash" || isFileTool(later.toolName);
  if (later.toolName === "bash") return isFileWrite(earlier.toolName);
  if (!isFileTool(earlier.toolName) || !isFileTool(later.toolName)) return false;
  if (!earlier.path || !later.path || earlier.path !== later.path) return false;
  return !(earlier.toolName === "read" && later.toolName === "read");
}

function abortedError(): BatchOrderError {
  return new BatchOrderError({ reason: "aborted", message: "Operation aborted" });
}

export function waitForDepsEffect(
  deps: readonly Promise<void>[],
  signal?: AbortSignal,
): Effect.Effect<void, BatchOrderError> {
  if (signal?.aborted) return Effect.fail(abortedError());
  if (deps.length === 0) return Effect.void;
  if (!signal) {
    return Effect.promise(() => Promise.all(deps).then(() => undefined));
  }
  return Effect.callback<void, BatchOrderError>((resume) => {
    let settled = false;
    const finish = (eff: Effect.Effect<void, BatchOrderError>): void => {
      if (settled) return;
      settled = true;
      signal.removeEventListener("abort", onAbort);
      resume(eff);
    };
    const onAbort = (): void => finish(Effect.fail(abortedError()));
    signal.addEventListener("abort", onAbort, { once: true });
    if (signal.aborted) {
      finish(Effect.fail(abortedError()));
      return Effect.void;
    }
    void Promise.all(deps).then(
      () => finish(Effect.void),
      (err) => finish(Effect.die(err)),
    );
    return Effect.sync(() => {
      settled = true;
      signal.removeEventListener("abort", onAbort);
    });
  });
}

export async function waitFor(deps: readonly Promise<void>[], signal?: AbortSignal): Promise<void> {
  const exit = await Effect.runPromiseExit(waitForDepsEffect(deps, signal));
  if (Exit.isSuccess(exit)) return;
  const err = Cause.findErrorOption(exit.cause);
  if (Option.isSome(err)) throw new Error(err.value.message);
  throw Cause.squash(exit.cause);
}

function createDeferred(): Deferred {
  let resolveFn: () => void = () => {};
  const promise = new Promise<void>((resolve) => {
    resolveFn = resolve;
  });
  return { promise, resolve: resolveFn };
}

const cancelledDeps = new WeakSet<Promise<void>>();
const queueInternals = new WeakMap<
  BatchOrderQueue,
  { running: Set<string>; tokenOf: (toolCallId: string) => Promise<void> | undefined }
>();

export function createBatchOrderQueue(homeDir: string = os.homedir()): BatchOrderQueue {
  const active = new Map<string, ActiveEntry>();
  const pendingDeps = new Map<string, Promise<void>[]>();
  const running = new Set<string>();

  const release = (toolCallId: string, cancel = false): void => {
    pendingDeps.delete(toolCallId);
    const entry = active.get(toolCallId);
    if (!entry) return;
    active.delete(toolCallId);
    if (cancel) cancelledDeps.add(entry.deferred.promise);
    entry.deferred.resolve();
  };

  const queue: BatchOrderQueue = {
    onToolCall(toolCallId: string, toolName: string, input: unknown, cwd: string): void {
      if (Result.isFailure(decodeToolCallId(toolCallId)) || Result.isFailure(decodeSafePathSegment(cwd))) return;
      if (Result.isFailure(decodeTrackedToolName(toolName))) return;
      if (active.has(toolCallId)) return;
      while (active.size >= MAX_ACTIVE_CALLS) {
        let victim: string | undefined;
        for (const id of active.keys()) {
          if (!running.has(id)) {
            victim = id;
            break;
          }
        }
        const fallback = active.keys().next();
        const evictId = victim ?? (fallback.done ? undefined : fallback.value);
        if (evictId === undefined) break;
        release(evictId, true);
      }
      const node: ToolCallDescriptor = {
        toolName,
        path: extractToolPath(toolName, input, cwd, homeDir),
      };
      const deps: Promise<void>[] = [];
      for (const prior of active.values()) {
        if (conflicts(prior.node, node)) deps.push(prior.deferred.promise);
      }
      if (deps.length > 0) pendingDeps.set(toolCallId, deps);
      active.set(toolCallId, { node, deferred: createDeferred() });
    },

    takeDeps(toolCallId: string): Promise<void>[] {
      const deps = pendingDeps.get(toolCallId) ?? [];
      pendingDeps.delete(toolCallId);
      return deps;
    },

    release: (toolCallId: string): void => release(toolCallId, false),

    releaseAll(): void {
      pendingDeps.clear();
      for (const [id, entry] of Array.from(active.entries())) {
        cancelledDeps.add(entry.deferred.promise);
        entry.deferred.resolve();
        if (running.has(id)) {
          active.set(id, { node: entry.node, deferred: createDeferred() });
        } else {
          active.delete(id);
        }
      }
    },

    pendingCount(): number {
      return active.size;
    },
  };
  queueInternals.set(queue, { running, tokenOf: (toolCallId) => active.get(toolCallId)?.deferred.promise });
  return queue;
}

export const batchOrderServiceLive: Layer.Layer<BatchOrderService, never, BatchOrderEnv> = Layer.effect(
  BatchOrderService,
  Effect.gen(function* () {
    const env = yield* BatchOrderEnv;
    return {
      queue: createBatchOrderQueue(env.homeDir()),
      waitForDeps: waitForDepsEffect,
    };
  }),
);

export function wrapBatchTool<TParams extends TSchema, TDetails, TState>(
  def: ToolDefinition<TParams, TDetails, TState>,
  queue: BatchOrderQueue,
  waitForDeps: BatchOrderServiceShape["waitForDeps"] = waitForDepsEffect,
): ToolDefinition<TParams, TDetails, TState> {
  return {
    ...def,
    async execute(toolCallId, params, signal, onUpdate, ctx) {
      const validCallId = Result.isSuccess(decodeToolCallId(toolCallId));
      const internals = queueInternals.get(queue);
      const selfToken = validCallId ? internals?.tokenOf(toolCallId) : undefined;
      const deps = validCallId ? queue.takeDeps(toolCallId) : [];
      const program = Effect.gen(function* () {
        yield* waitForDeps(deps, signal);
        // Yield one microtask on empty deps so a synchronous releaseAll() cancels before def.execute runs.
        if (deps.length === 0) yield* Effect.promise(() => Promise.resolve());
        if (signal?.aborted) {
          return yield* Effect.fail(abortedError());
        }
        if (deps.some((dep) => cancelledDeps.has(dep)) || (selfToken !== undefined && cancelledDeps.has(selfToken))) {
          return yield* Effect.fail(abortedError());
        }
        if (validCallId) internals?.running.add(toolCallId);
        return yield* Effect.promise(() => def.execute(toolCallId, params, signal, onUpdate, ctx));
      }).pipe(
        Effect.ensuring(
          Effect.sync(() => {
            if (validCallId) {
              internals?.running.delete(toolCallId);
              queue.release(toolCallId);
            }
          }),
        ),
      );
      const exit = await Effect.runPromiseExit(program);
      if (Exit.isSuccess(exit)) return exit.value;
      const err = Cause.findErrorOption(exit.cause);
      if (Option.isSome(err)) throw new Error(err.value.message);
      throw Cause.squash(exit.cause);
    },
  };
}

function ownToolOverride(
  tools: BatchOrderOptions["tools"],
  name: TrackedToolName,
): ToolDefinition<any, any, any> | undefined {
  if (!tools || typeof tools !== "object" || !Object.hasOwn(tools, name)) return undefined;
  return tools[name];
}

/**
 * Pi's own `read` and `bash`, built with the options Pi gives them (`images.autoResize`, `shellPath`,
 * `shellCommandPrefix`). They are built again for each call because the settings cannot be read at load and can
 * change in a session.
 */
function builtInWithSettings(pi: BatchOrderApi, name: "read" | "bash", cwd: string): ToolDefinition<any, any, any> {
  const build = (): ToolDefinition<any, any, any> => {
    const settings = SettingsManager.inMemory(pi.getSettings?.() ?? {});
    return name === "read"
      ? createReadToolDefinition(cwd, { autoResizeImages: settings.getImageAutoResize() })
      : createBashToolDefinition(cwd, {
          commandPrefix: settings.getShellCommandPrefix(),
          shellPath: settings.getShellPath(),
        });
  };
  const atLoad: ToolDefinition<any, any, any> = name === "read" ? createReadToolDefinition(cwd) : createBashToolDefinition(cwd);
  return { ...atLoad, execute: (...call) => build().execute(...call) };
}

export function installBatchOrderEffect(
  pi: BatchOrderApi,
  options?: BatchOrderOptions,
): Effect.Effect<void, never, BatchOrderEnv | BatchOrderService> {
  return Effect.gen(function* () {
    const envSvc = yield* BatchOrderEnv;
    if (!enabled(envSvc.env())) return;
    const { queue, waitForDeps } = yield* BatchOrderService;
    const baseCwd = envSvc.cwd();
    const tools = options?.tools;

    pi.registerTool(wrapBatchTool(ownToolOverride(tools, "read") ?? builtInWithSettings(pi, "read", baseCwd), queue, waitForDeps));
    pi.registerTool(wrapBatchTool(ownToolOverride(tools, "write") ?? createWriteToolDefinition(baseCwd), queue, waitForDeps));
    pi.registerTool(wrapBatchTool(ownToolOverride(tools, "edit") ?? createEditToolDefinition(baseCwd), queue, waitForDeps));
    pi.registerTool(wrapBatchTool(ownToolOverride(tools, "bash") ?? builtInWithSettings(pi, "bash", baseCwd), queue, waitForDeps));

    pi.on("tool_call", (event, ctx) => {
      const candidateCwd = typeof ctx?.cwd === "string" && ctx.cwd.trim() && !ctx.cwd.includes("\0") ? ctx.cwd : baseCwd;
      queue.onToolCall(event.toolCallId, event.toolName, event.input, candidateCwd);
    });

    pi.on("tool_execution_end", (event) => {
      queue.release(event.toolCallId);
    });

    pi.on("agent_end", () => {
      queue.releaseAll();
    });
  });
}

export default function vulpineBatchOrder(
  pi: BatchOrderApi,
  env: NodeJS.ProcessEnv = process.env,
  options?: BatchOrderOptions,
): void {
  const layer = Layer.provideMerge(batchOrderServiceLive, batchOrderEnvLive(env, options));
  Effect.runSync(Effect.provide(installBatchOrderEffect(pi, options), layer));
}
