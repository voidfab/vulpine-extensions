import { spyOn } from "bun:test";
import * as childProcess from "node:child_process";
import { spawn, spawnSync, type ChildProcess, type SpawnOptions, type SpawnSyncOptionsWithStringEncoding, type SpawnSyncReturns } from "node:child_process";
import { existsSync, realpathSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { Readable, type Writable } from "node:stream";
import { answeringPi, assertInFixture, FixtureRefusal } from "./fixtures.ts";

export { answeringPi, fixtureDir, FixtureRefusal, removeFixture, restoreEnv, toolHost } from "./fixtures.ts";

/** The tools a test never runs for real. Only a fake inside the fixture. */
export const NEVER_REAL = ["ssh", "scp", "rsync", "cargo", "herdr"] as const;

export type RealTool = "bun" | "node" | "python3" | "git";

/** The absolute path of a real toolchain binary a test may run, or null when
 * this host has none (the test then skips). */
export function realTool(name: RealTool): string | null {
  const found =
    name === "bun" ? process.execPath : name === "node" ? Bun.which("node") : name === "python3" ? "/usr/bin/python3" : "/usr/bin/git";
  return found && path.isAbsolute(found) && existsSync(found) ? found : null;
}

const REAL_TOOLS: RealTool[] = ["bun", "node", "python3", "git"];

/** The checked binary: inside `fixture` (a fake), or exactly one of the real
 * toolchain paths. Anything else throws FixtureRefusal. */
export function assertRunnable(bin: string, fixture?: string): string {
  if (!path.isAbsolute(bin)) {
    throw new FixtureRefusal(`refused ${JSON.stringify(bin)}: a bare or relative name resolves on PATH; name a fake inside the fixture folder or a real tool by realTool()`);
  }
  if (fixture) {
    try {
      return assertInFixture(fixture, bin);
    } catch (error) {
      if (!(error instanceof FixtureRefusal)) throw error;
    }
  }
  const base = path.basename(bin);
  if ((/* SAFETY: runtime contract guarantees narrowed type at this boundary */ NEVER_REAL as readonly string[]).includes(base)) {
    throw new FixtureRefusal(`refused ${bin}: ${base} runs in a test only as a fake inside the test's fixture folder`);
  }
  const real = existsSync(bin) ? realpathSync(bin) : bin;
  for (const name of REAL_TOOLS) {
    const tool = realTool(name);
    if (tool && (bin === tool || real === realpathSync(tool))) return bin;
  }
  throw new FixtureRefusal(`refused ${bin}: not a fake inside the fixture folder and not one of the real tools (${REAL_TOOLS.join(", ")})`);
}

export type RunOptions = { fixture?: string; refused?: string[] };

/** spawnSync through the checks above (utf8 output). */
export function runSync(
  bin: string,
  args: string[],
  opts: Omit<SpawnSyncOptionsWithStringEncoding, "encoding"> & RunOptions = {},
): SpawnSyncReturns<string> {
  const { fixture, refused, ...rest } = opts;
  try {
    assertRunnable(bin, fixture);
  } catch (error) {
    refused?.push(bin);
    throw error;
  }
  return spawnSync(bin, args, { timeout: 60_000, ...rest, encoding: "utf8" });
}

/** spawn (not awaited) through the same checks: a child fed on stdin. */
export function runChild(bin: string, args: string[], opts: SpawnOptions & RunOptions = {}): ChildProcess {
  const { fixture, refused, ...rest } = opts;
  try {
    assertRunnable(bin, fixture);
  } catch (error) {
    refused?.push(bin);
    throw error;
  }
  return spawn(bin, args, rest);
}

/** A pi whose exec runs a real process, only through runSync's checks (the
 * extension's own `/usr/bin/python3 <script>` calls, a fake inside `fixture`). */
export function processPi(opts: RunOptions & { env?: NodeJS.ProcessEnv } = {}): any {
  return answeringPi((bin, args) => {
    const r = runSync(bin, args, { fixture: opts.fixture, refused: opts.refused, env: opts.env ?? process.env });
    return { code: r.status ?? 1, stdout: r.stdout ?? "", stderr: r.stderr ?? "" };
  });
}

/** A child started by runChild, in Bun.spawn's shape: web streams for stdout and stderr, `exited` (the exit code, or
 * 128 + the signal's number) and `kill`. A test written against Bun.spawn moves onto the runner without rewriting its
 * stream reads. Spawn with stdio ["pipe", "pipe", "pipe"]. */
export type WebChild = {
  stdin: Writable;
  stdout: ReadableStream<Uint8Array>;
  stderr: ReadableStream<Uint8Array>;
  exited: Promise<number>;
  kill(signal?: NodeJS.Signals): void;
};

/** The most bytes a WebChild stream holds unread: past it the stream stops pulling, the child's pipe fills and the
 * child blocks on its next write (the child's own backpressure, as Bun.spawn gives it). */
export const WEB_CHILD_HIGH_WATER_BYTES = 64 * 1024;

/** A node stream as a pull-based web ReadableStream. The node stream stays paused (a "readable" listener, never a
 * flowing "data" one); each pull() reads what node has buffered, only when the web queue is under
 * WEB_CHILD_HIGH_WATER_BYTES, so nothing is read ahead of the consumer's demand. */
export function webReadable(readable: Readable): ReadableStream<Uint8Array> {
  let failure: unknown;
  let ended = false;
  let cancelled = false;
  let wake: (() => void) | undefined;
  const signal = () => {
    const resume = wake;
    wake = undefined;
    resume?.();
  };
  const cleanup = () => {
    readable.off("readable", signal);
    readable.off("end", onEnd);
    readable.off("error", onError);
    readable.off("close", onClose);
  };
  const onEnd = () => {
    ended = true;
    signal();
  };
  const onError = (error: unknown) => {
    failure = error;
    signal();
    if (cancelled) cleanup();
  };
  const onClose = () => {
    if (cancelled) {
      cleanup();
      return;
    }
    if (!readable.readableEnded) failure ??= new FixtureRefusal("web child stream closed before EOF");
    signal();
  };
  readable.on("readable", signal);
  readable.once("end", onEnd);
  readable.once("error", onError);
  readable.once("close", onClose);
  return new ReadableStream<Uint8Array>(
    {
      async pull(controller) {
        for (;;) {
          if (cancelled) return;
          if (failure !== undefined) {
            cleanup();
            controller.error(failure);
            return;
          }
          const room = Math.max(1, Math.floor(controller.desiredSize ?? 0));
          const available = Math.max(1, readable.readableLength);
          const chunk: Buffer | null = readable.read(Math.min(room, available, WEB_CHILD_HIGH_WATER_BYTES));
          if (chunk !== null) {
            controller.enqueue(new Uint8Array(chunk));
            return;
          }
          if (ended || readable.readableEnded) {
            cleanup();
            controller.close();
            return;
          }
          await new Promise<void>((resolve) => {
            wake = resolve;
          });
        }
      },
      cancel() {
        cancelled = true;
        readable.off("readable", signal);
        readable.off("end", onEnd);
        signal(); // Retire an original pull already waiting for bytes, not just its pipe.
        readable.destroy(); // Error/close handlers remain until destruction finishes.
      },
    },
    new ByteLengthQueuingStrategy({ highWaterMark: WEB_CHILD_HIGH_WATER_BYTES }),
  );
}

export function webChild(child: ChildProcess): WebChild {
  if (!child.stdin || !child.stdout || !child.stderr) throw new FixtureRefusal("webChild needs stdio [\"pipe\", \"pipe\", \"pipe\"]");
  const exited = new Promise<number>((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve(code ?? 128 + (signal ? os.constants.signals[signal] : 0)));
  });
  return {
    stdin: child.stdin,
    stdout: webReadable(child.stdout),
    stderr: webReadable(child.stderr),
    exited,
    kill: (signal) => {
      child.kill(signal);
    },
  };
}

/** A spy on node:child_process's spawn that refuses every call: a test proves the code under test starts no process
 * without importing child_process itself. Restore it with mockRestore(). */
export function refusingSpawn() {
  return spyOn(childProcess, "spawn").mockImplementation(() => {
    throw new FixtureRefusal("refused spawn: the code under test must start no process here");
  });
}
