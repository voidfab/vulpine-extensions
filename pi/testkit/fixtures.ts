import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
export type HerdrRunner = (bin: string, args: string[], stdin?: string) => Promise<{ code: number; stdout: string; stderr: string }>;

export type ExecResult = { code: number; stdout: string; stderr: string; killed?: boolean };
export type ExecAnswer = (bin: string, args: string[], opts?: any) => Promise<Partial<ExecResult>> | Partial<ExecResult>;

/** A spawn the fixture refused: the test named a binary it does not own. */
export class FixtureRefusal extends Error {
  constructor(message: string) {
    super(message);
    this.name = "FixtureRefusal";
  }
}

/** The PATH every fixture child gets: no user tool folder, so no real herdr. */
export const FIXTURE_PATH = "/usr/bin:/bin";

function tempRoot(): string {
  return realpathSync(os.tmpdir());
}

/** A fresh folder for one test, under the system temp root, by real path. */
export function fixtureDir(prefix: string): string {
  if (!/^[A-Za-z0-9_-]{1,40}$/.test(prefix)) throw new FixtureRefusal(`fixture prefix ${JSON.stringify(prefix)}: letters, digits, - and _ only`);
  return realpathSync(mkdtempSync(path.join(tempRoot(), `${prefix}-`)));
}

/** Remove a folder fixtureDir made; anything outside the temp root is refused. */
export function removeFixture(dir: string): void {
  if (!dir) return;
  const root = tempRoot();
  const real = existsSync(dir) ? realpathSync(dir) : path.resolve(dir);
  if (!real.startsWith(`${root}${path.sep}`)) throw new FixtureRefusal(`refusing to remove ${dir}: not under the temp root ${root}`);
  rmSync(real, { recursive: true, force: true });
}

/** Put the env back IN PLACE from a `{ ...process.env }`
 * copy. Never `process.env = saved`: bun then holds a plain object, its native
 * env stops following it, and os.tmpdir() reads the real system temp root. */
export function restoreEnv(saved: NodeJS.ProcessEnv): void {
  for (const key of Object.keys(process.env)) if (!(key in saved)) delete process.env[key];
  for (const [key, value] of Object.entries(saved)) {
    if (value === undefined) delete process.env[key];
    else if (process.env[key] !== value) process.env[key] = value;
  }
}

/** The binary's checked path: absolute, inside `dir`, and (when it exists)
 * resolving inside `dir`. Anything else throws FixtureRefusal. */
export function assertInFixture(dir: string, bin: string): string {
  if (!dir || !path.isAbsolute(dir)) throw new FixtureRefusal(`no fixture folder (${JSON.stringify(dir)}): a herdr test spawns only inside its own temp folder`);
  if (!path.isAbsolute(bin)) {
    throw new FixtureRefusal(`refused ${JSON.stringify(bin)}: a bare or relative name resolves on PATH (the real herdr); name the fake by absolute path inside ${dir}`);
  }
  const root = existsSync(dir) ? realpathSync(dir) : path.resolve(dir);
  const given = path.resolve(bin);
  const inside = (p: string) => p.startsWith(`${root}${path.sep}`) || p.startsWith(`${path.resolve(dir)}${path.sep}`);
  if (!inside(given)) throw new FixtureRefusal(`refused ${bin}: outside the fixture folder ${dir}`);
  if (existsSync(given)) {
    const real = realpathSync(given);
    if (!real.startsWith(`${root}${path.sep}`)) throw new FixtureRefusal(`refused ${bin}: it resolves to ${real}, outside the fixture folder ${dir}`);
    return real;
  }
  return given;
}

function spawnInFixture(dir: string, bin: string, args: string[], stdin?: string): ExecResult {
  const real = assertInFixture(dir, bin);
  if (!existsSync(real)) throw new Error(`${bin} not found`);
  const r = spawnSync(real, args, { encoding: "utf8", input: stdin, env: { PATH: FIXTURE_PATH, HOME: dir }, timeout: 20_000 });
  return { code: r.status ?? 1, stdout: r.stdout ?? "", stderr: r.stderr ?? "" };
}

/** A HerdrRunner that runs only binaries inside `dir` (a missing one throws
 * "not found", so the candidate loops move on as they do in production). */
export function fixtureRunner(dir: string, refused: string[] = []): HerdrRunner {
  return async (bin, args, stdin) => {
    try {
      return spawnInFixture(dir, bin, args, stdin);
    } catch (error) {
      if (error instanceof FixtureRefusal) refused.push(bin);
      throw error;
    }
  };
}

export type FixturePiOptions = {
  /** Bare names the code under test uses, mapped to a fake inside `dir`. */
  alias?: Record<string, string>;
  /** Every exec, in order, before any answer or spawn. */
  calls?: { bin: string; args: string[] }[];
  /** Answered without spawning when it returns a result (python3 and the like). */
  answer?: (bin: string, args: string[]) => Partial<ExecResult> | undefined;
  /** Every refused binary, so a test can say none was asked for. */
  refused?: string[];
};

/** A pi whose exec spawns, with no shell, only a binary inside `dir` (a
 * `{stdin}` exec option, from stdinThroughPi, is fed to the child). */
export function fixturePi(dir: string, opts: FixturePiOptions = {}) {
  return answeringPi(async (bin, args, execOpts) => {
    opts.calls?.push({ bin, args });
    const answered = opts.answer?.(bin, args);
    if (answered) return answered;
    const target = opts.alias?.[bin] ?? bin;
    try {
      return spawnInFixture(dir, target, args, typeof execOpts?.stdin === "string" ? execOpts.stdin : undefined);
    } catch (error) {
      if (error instanceof FixtureRefusal) opts.refused?.push(bin);
      throw error;
    }
  });
}

/** A pi whose exec is `answer` and nothing else: it never spawns a process.
 * `killed` (pi's timeout flag) passes through when the answer gives it. */
export function answeringPi(answer: ExecAnswer): any {
  return {
    exec: async (bin: string, args: string[], opts?: any): Promise<ExecResult> => {
      const r = await answer(bin, args, opts);
      return { code: r.code ?? 0, stdout: r.stdout ?? "", stderr: r.stderr ?? "", ...(r.killed !== undefined ? { killed: r.killed } : {}) };
    },
  };
}

/** The extension host a registered-tool test needs: tools land in `tools`,
 * exec is `answer` (never a spawn unless the answer is a fixturePi's exec). */
export function toolHost(tools: Map<string, any>, answer: ExecAnswer): any {
  return {
    on() {},
    registerTool(tool: any) {
      tools.set(tool.name, tool);
    },
    exec: answeringPi(answer).exec,
  };
}
