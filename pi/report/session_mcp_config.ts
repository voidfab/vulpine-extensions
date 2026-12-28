// Builds a per-session MCP configuration for mcp.ts (Claude Code, Codex, OpenCode).

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { randomBytes } from "node:crypto";
import { closeSync, constants as fsConstants, fstatSync, openSync, readFileSync } from "node:fs";
import { chmod, lstat, mkdir, open, rename, rm } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { harnessKind, type HarnessKind } from "./harness.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

export const SESSION_MCP_SERVER_KEY = "vulpine-report";
export const CODEX_MCP_SERVER_KEY = "vulpine_report";
export const CODEX_ENV_VARS = [
  "HERDR_ENV",
  "HERDR_PANE_ID",
  "VULPINE_AGENT_REPORT_DIR",
  "VULPINE_ROOM_FILE",
  "VULPINE_HANDOFFS_LEDGER",
  "VULPINE_STAGE_MISSION",
] as const;

const STALE_KEY_RE = /^vulpine[-_]report$/i;
const STALE_CMD_RE = /vulpine-report[-/]mcp/i;
const DEFAULT_MCP_SCRIPT = fileURLToPath(new URL("./mcp.ts", import.meta.url));
const CONTROL_RE = /\p{Cc}|\p{Bidi_Control}/u;
const FORBIDDEN_KEYS = new Set(["__proto__", "constructor", "prototype"]);
const DANGEROUS_ENV_RE =
  /^(?:DYLD_|LD_)|^(?:NODE_OPTIONS|NODE_EXTRA_CA_CERTS|NODE_PATH|BASH_ENV|ENV|ZDOTDIR|IFS|PYTHONSTARTUP|PYTHONPATH|PYTHONHOME|RUBYOPT|RUBYLIB|PERL5OPT|PERL5LIB|GCONV_PATH|GIT_SSH_COMMAND|GIT_EXEC_PATH)$/i;
const ENV_NAME_RE = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
const MAX_CLAUDE_CONFIG_BYTES = 4 * 1024 * 1024;

export class SessionMcpConfigError extends Data.TaggedError("SessionMcpConfigError")<{
  readonly code: "invalid_options" | "symlink_target" | "write_failed";
  readonly message: string;
}> {}

export class PersistentClaudeMcpError extends Data.TaggedError("PersistentClaudeMcpError")<{
  readonly code: "stale_persistent_mcp" | "invalid_config" | "unreadable_config";
  readonly source: string;
  readonly keys: readonly string[];
  readonly message: string;
}> {}

export type McpEntryOptions = {
  readonly kind?: HarnessKind;
  readonly serverName?: string;
  readonly command?: string;
  readonly serverScript?: string;
  readonly args?: readonly string[];
  readonly env?: Readonly<Record<string, string>>;
  readonly envVars?: readonly string[];
};

export type SessionMcpConfigOptions = McpEntryOptions & {
  readonly configPath?: string;
  readonly dir?: string;
  readonly filename?: string;
};

export type ClaudeMcpServerEntry = {
  readonly type: "stdio";
  readonly command: string;
  readonly args: readonly string[];
  readonly env: Readonly<Record<string, string>>;
};

export type ClaudeMcpConfig = {
  readonly mcpServers: Readonly<Record<string, ClaudeMcpServerEntry>>;
};

export type CodexMcpServerEntry = {
  readonly command: string;
  readonly args: readonly string[];
  readonly env_vars: readonly string[];
  readonly env?: Readonly<Record<string, string>>;
};

export type OpencodeMcpServerEntry = {
  readonly type: "local";
  readonly command: readonly string[];
  readonly enabled: true;
  readonly environment?: Readonly<Record<string, string>>;
};

export type OpencodeMcpConfig = {
  readonly mcp: Readonly<Record<string, OpencodeMcpServerEntry>>;
};

export type SessionMcpConfigResult = {
  readonly kind: HarnessKind;
  readonly configPath: string;
  readonly claudeArgs: readonly string[];
  readonly claudeConfig: ClaudeMcpConfig;
  readonly codexEntry: CodexMcpServerEntry;
  readonly codexToml: string;
  readonly opencodeEntry: OpencodeMcpServerEntry;
  readonly opencodeConfig: OpencodeMcpConfig;
  readonly cleanup: () => Promise<void>;
};

export const SafeMcpStringSchema = Schema.String.check(Schema.makeFilter((s) => s.length > 0 && !CONTROL_RE.test(s)));
export const SafeMcpEnvNameSchema = Schema.String.check(
  Schema.makeFilter((k) => ENV_NAME_RE.test(k) && !FORBIDDEN_KEYS.has(k) && !DANGEROUS_ENV_RE.test(k)),
);
const SafeMcpEnvValueSchema = Schema.String.check(Schema.makeFilter((v) => !CONTROL_RE.test(v)));
export const McpServerNameSchema = Schema.String.check(
  Schema.makeFilter((s) => /^[A-Za-z0-9_-]{1,64}$/.test(s) && !FORBIDDEN_KEYS.has(s)),
);
const CodexTomlKeySchema = Schema.String.check(Schema.makeFilter((s) => /^[A-Za-z0-9_]{1,64}$/.test(s)));
const SafeConfigFilenameSchema = Schema.String.check(
  Schema.makeFilter((f) => f.length > 0 && !CONTROL_RE.test(f) && f !== "." && f !== ".." && !f.includes("/") && !f.includes("\\")),
);
const PlainRecordSchema = Schema.Record(Schema.String, Schema.Unknown);

const decodeSafeString = Schema.decodeUnknownResult(SafeMcpStringSchema);
const decodeSafeEnvName = Schema.decodeUnknownResult(SafeMcpEnvNameSchema);
const decodeSafeEnvValue = Schema.decodeUnknownResult(SafeMcpEnvValueSchema);
const decodeServerName = Schema.decodeUnknownResult(McpServerNameSchema);
const decodeCodexTomlKey = Schema.decodeUnknownResult(CodexTomlKeySchema);
const decodeSafeFilename = Schema.decodeUnknownResult(SafeConfigFilenameSchema);
const decodePlainRecord = Schema.decodeUnknownResult(PlainRecordSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);
const decodeArgString = Schema.decodeUnknownResult(Schema.String.check(Schema.makeFilter((s) => !CONTROL_RE.test(s))));

function invalidOption(message: string): SessionMcpConfigError {
  return new SessionMcpConfigError({ code: "invalid_options", message });
}

function runSyncTyped<A, E>(effect: Effect.Effect<A, E>): A {
  const outcome = Effect.runSync(Effect.result(effect));
  if (Result.isSuccess(outcome)) return outcome.success;
  throw outcome.failure;
}

async function runPromiseTyped<A, E>(effect: Effect.Effect<A, E>): Promise<A> {
  const outcome = await Effect.runPromise(Effect.result(effect));
  if (Result.isSuccess(outcome)) return outcome.success;
  throw outcome.failure;
}

function validateEnvMapEffect(
  rawEnv: Readonly<Record<string, string>> | undefined,
): Effect.Effect<Record<string, string>, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const env: Record<string, string> = {};
    if (!rawEnv) return env;
    for (const [k, v] of Object.entries(rawEnv)) {
      if (Result.isFailure(decodeSafeEnvName(k)) || Result.isFailure(decodeSafeEnvValue(v))) {
        return yield* Effect.fail(invalidOption(`invalid env entry for ${k}`));
      }
      env[k] = v;
    }
    return env;
  });
}

function validateEnvVarsListEffect(
  rawVars: readonly string[] | undefined,
): Effect.Effect<string[], SessionMcpConfigError> {
  return Effect.gen(function* () {
    const envVars = rawVars ? [...rawVars] : [...CODEX_ENV_VARS];
    for (const name of envVars) {
      if (Result.isFailure(decodeSafeEnvName(name))) {
        return yield* Effect.fail(invalidOption(`invalid envVars entry: ${String(name)}`));
      }
    }
    return envVars;
  });
}

function resolveEntryEffect(options: McpEntryOptions = {}, kindOverride?: HarnessKind) {
  return Effect.gen(function* () {
    const rawKind = kindOverride ?? options.kind ?? "claude";
    const kind = harnessKind(rawKind);
    if (!kind) return yield* Effect.fail(invalidOption(`unsupported harness kind: ${String(rawKind)}`));
    const serverScript = options.serverScript ?? DEFAULT_MCP_SCRIPT;
    if (Result.isFailure(decodeSafeString(serverScript))) return yield* Effect.fail(invalidOption("invalid serverScript"));
    const command = options.command ?? (/\.m?js$/i.test(serverScript) ? "node" : process.execPath);
    if (Result.isFailure(decodeSafeString(command))) return yield* Effect.fail(invalidOption("invalid command"));
    const args = options.args ? [...options.args] : [serverScript, "--kind", kind];
    if (args.some((arg) => Result.isFailure(decodeArgString(arg)))) {
      return yield* Effect.fail(invalidOption("invalid argument in args"));
    }
    const env = yield* validateEnvMapEffect(options.env);
    const envVars = yield* validateEnvVarsListEffect(options.envVars);
    const serverName = options.serverName ?? SESSION_MCP_SERVER_KEY;
    if (Result.isFailure(decodeServerName(serverName))) {
      return yield* Effect.fail(invalidOption(`invalid serverName: ${serverName}`));
    }
    return { kind, serverName, command, args, env, envVars };
  });
}

function claudeMcpArgsEffect(configPath: string): Effect.Effect<readonly string[], SessionMcpConfigError> {
  return Result.isSuccess(decodeSafeString(configPath))
    ? Effect.succeed(["--mcp-config", configPath])
    : Effect.fail(invalidOption("invalid configPath"));
}

/** CLI argument pair for `claude --mcp-config <path>`. */
export function claudeMcpArgs(configPath: string): readonly string[] {
  return runSyncTyped(claudeMcpArgsEffect(configPath));
}

function buildClaudeMcpConfigEffect(options: McpEntryOptions = {}): Effect.Effect<ClaudeMcpConfig, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const { serverName, command, args, env } = yield* resolveEntryEffect(options, options.kind ?? "claude");
    return { mcpServers: { [serverName]: { type: "stdio" as const, command, args, env } } };
  });
}

/** Build a Claude-compatible `{ mcpServers: { ... } }` config object. */
export function buildClaudeMcpConfig(options: McpEntryOptions = {}): ClaudeMcpConfig {
  return runSyncTyped(buildClaudeMcpConfigEffect(options));
}

function buildCodexMcpEntryEffect(options: McpEntryOptions = {}): Effect.Effect<CodexMcpServerEntry, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const { command, args, env, envVars } = yield* resolveEntryEffect(options, "codex");
    return { command, args, env_vars: envVars, ...(Object.keys(env).length > 0 ? { env } : {}) };
  });
}

/** Build a Codex `[mcp_servers.vulpine_report]` config entry object. */
export function buildCodexMcpEntry(options: McpEntryOptions = {}): CodexMcpServerEntry {
  return runSyncTyped(buildCodexMcpEntryEffect(options));
}

function formatCodexMcpTomlEffect(options: McpEntryOptions = {}): Effect.Effect<string, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const key = options.serverName ?? CODEX_MCP_SERVER_KEY;
    if (Result.isFailure(decodeCodexTomlKey(key))) {
      return yield* Effect.fail(invalidOption(`invalid codex TOML key: ${key}`));
    }
    const entry = yield* buildCodexMcpEntryEffect(options);
    const lines = [
      `[mcp_servers.${key}]`,
      `command = ${JSON.stringify(entry.command)}`,
      `args = [${entry.args.map((a) => JSON.stringify(a)).join(", ")}]`,
      `env_vars = [${entry.env_vars.map((v) => JSON.stringify(v)).join(", ")}]`,
    ];
    if (entry.env && Object.keys(entry.env).length > 0) {
      lines.push("", `[mcp_servers.${key}.env]`);
      for (const [k, v] of Object.entries(entry.env)) {
        lines.push(`${JSON.stringify(k)} = ${JSON.stringify(v)}`);
      }
    }
    return `${lines.join("\n")}\n`;
  });
}

/** Format a Codex TOML `[mcp_servers.vulpine_report]` block for a stage launch. */
export function formatCodexMcpToml(options: McpEntryOptions = {}): string {
  return runSyncTyped(formatCodexMcpTomlEffect(options));
}

function buildOpencodeMcpConfigEffect(options: McpEntryOptions = {}): Effect.Effect<OpencodeMcpConfig, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const { serverName, command, args, env } = yield* resolveEntryEffect(options, "opencode");
    return {
      mcp: {
        [serverName]: {
          type: "local" as const,
          command: [command, ...args],
          enabled: true as const,
          ...(Object.keys(env).length > 0 ? { environment: env } : {}),
        },
      },
    };
  });
}

/** Build an OpenCode `{ mcp: { ... } }` config object. */
export function buildOpencodeMcpConfig(options: McpEntryOptions = {}): OpencodeMcpConfig {
  return runSyncTyped(buildOpencodeMcpConfigEffect(options));
}

function resolveConfigPathEffect(options: SessionMcpConfigOptions): Effect.Effect<string, SessionMcpConfigError> {
  return Effect.gen(function* () {
    if (options.configPath !== undefined) {
      if (Result.isFailure(decodeSafeString(options.configPath))) {
        return yield* Effect.fail(invalidOption("configPath or dir is required"));
      }
      return path.resolve(options.configPath);
    }
    if (Result.isFailure(decodeSafeString(options.dir))) {
      return yield* Effect.fail(invalidOption("configPath or dir is required"));
    }
    const filename = options.filename ?? "vulpine-report-mcp.json";
    if (Result.isFailure(decodeSafeFilename(filename))) {
      return yield* Effect.fail(invalidOption("invalid filename"));
    }
    return path.resolve(path.join(options.dir!, filename));
  });
}

async function writeSessionConfigAtomicFs(configPath: string, payload: string): Promise<void> {
  const existing = await lstat(configPath).catch(() => {
    return null;
  });
  if (existing?.isSymbolicLink()) {
    throw new SessionMcpConfigError({ code: "symlink_target", message: `refusing to overwrite symlink: ${configPath}` });
  }
  const parent = path.dirname(configPath);
  await mkdir(parent, { recursive: true, mode: 0o700 });
  const stagePath = path.join(parent, `.${path.basename(configPath)}.${process.pid}.${randomBytes(8).toString("hex")}.tmp`);
  const handle = await open(stagePath, fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW, 0o600);
  let closed = false;
  try {
    await handle.chmod(0o600);
    await handle.writeFile(payload, "utf8");
    await handle.close();
    closed = true;
    await rename(stagePath, configPath);
    await chmod(configPath, 0o600);
  } catch (error) {
    if (!closed) {
      await handle.close().catch(() => {
      });
    }
    await rm(stagePath, { force: true }).catch(() => {
    });
    throw error;
  }
}

export function buildSessionMcpConfigEffect(options: SessionMcpConfigOptions): Effect.Effect<SessionMcpConfigResult, SessionMcpConfigError> {
  return Effect.gen(function* () {
    const resolved = yield* resolveEntryEffect(options);
    const configPath = yield* resolveConfigPathEffect(options);
    const claudeConfig = yield* buildClaudeMcpConfigEffect({ ...options, kind: resolved.kind });
    const codexEntry = yield* buildCodexMcpEntryEffect(options);
    const codexToml = yield* formatCodexMcpTomlEffect({ ...options, serverName: options.serverName ?? CODEX_MCP_SERVER_KEY });
    const opencodeConfig = yield* buildOpencodeMcpConfigEffect(options);
    const opencodeEntry = opencodeConfig.mcp[resolved.serverName];

    const payload =
      resolved.kind === "opencode"
        ? `${JSON.stringify(opencodeConfig, null, 2)}\n`
        : resolved.kind === "codex"
          ? configPath.endsWith(".toml")
            ? codexToml
            : `${JSON.stringify({ mcp_servers: { [CODEX_MCP_SERVER_KEY]: codexEntry } }, null, 2)}\n`
          : `${JSON.stringify(claudeConfig, null, 2)}\n`;

    yield* Effect.tryPromise({
      try: () => writeSessionConfigAtomicFs(configPath, payload),
      catch: (error) =>
        error instanceof SessionMcpConfigError
          ? error
          : new SessionMcpConfigError({
              code: "write_failed",
              message: `failed to write session MCP config: ${errorMessage(error)}`,
            }),
    });

    const claudeArgs = yield* claudeMcpArgsEffect(configPath);
    return {
      kind: resolved.kind,
      configPath,
      claudeArgs,
      claudeConfig,
      codexEntry,
      codexToml,
      opencodeEntry,
      opencodeConfig,
      cleanup: async () => {
        await rm(configPath, { force: true });
      },
    };
  });
}

/** Stage an ephemeral 0o600 session-scoped MCP config JSON and return per-harness builders. */
export function buildSessionMcpConfig(options: SessionMcpConfigOptions): Promise<SessionMcpConfigResult> {
  return runPromiseTyped(buildSessionMcpConfigEffect(options));
}

function collectStaleMcpKeysEffect(
  servers: unknown,
  prefix: string,
  source: string,
  out: string[],
): Effect.Effect<void, PersistentClaudeMcpError> {
  return Effect.gen(function* () {
    if (servers === undefined) return;
    const rec = decodePlainRecord(servers);
    if (Result.isFailure(rec)) {
      return yield* Effect.fail(invalidConfigError(source, `${source}: ${prefix} must be an object`, [prefix]));
    }
    for (const [key, entry] of Object.entries(rec.success)) {
      if (STALE_KEY_RE.test(key)) {
        out.push(`${prefix}.${key}`);
        continue;
      }
      const entryRec = decodePlainRecord(entry);
      if (Result.isSuccess(entryRec)) {
        const rawArgs = entryRec.success.args;
        const cmd = [entryRec.success.command, ...(Array.isArray(rawArgs) ? rawArgs : [])]
          .filter((part): part is string => Result.isSuccess(decodeString(part)))
          .join(" ");
        if (STALE_CMD_RE.test(cmd)) out.push(`${prefix}.${key}`);
      }
    }
  });
}

const MISSING_CONFIG = Symbol("missing_config");

function unreadableConfigError(source: string, message: string): PersistentClaudeMcpError {
  return new PersistentClaudeMcpError({ code: "unreadable_config", source, keys: [], message });
}

function invalidConfigError(source: string, message: string, keys: readonly string[] = []): PersistentClaudeMcpError {
  return new PersistentClaudeMcpError({ code: "invalid_config", source, keys, message });
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function errnoCode(error: unknown): unknown {
  return typeof error === "object" && error !== null && "code" in error ? error.code : undefined;
}

function readClaudeConfigRaw(target: string): string | typeof MISSING_CONFIG {
  let fd: number;
  try {
    fd = openSync(target, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW | fsConstants.O_NONBLOCK);
  } catch (error: unknown) {
    const code = errnoCode(error);
    if (code === "ENOENT") return MISSING_CONFIG;
    if (code === "ELOOP") throw unreadableConfigError(target, `refusing non-regular Claude config path: ${target}`);
    throw unreadableConfigError(target, `cannot inspect ${target}: ${errorMessage(error)}`);
  }
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile()) {
      throw unreadableConfigError(target, `refusing non-regular Claude config path: ${target}`);
    }
    if (stat.size > MAX_CLAUDE_CONFIG_BYTES) {
      throw invalidConfigError(target, `Claude config exceeds ${MAX_CLAUDE_CONFIG_BYTES} bytes: ${target}`);
    }
    const raw = readFileSync(fd, "utf8");
    if (Buffer.byteLength(raw, "utf8") > MAX_CLAUDE_CONFIG_BYTES) {
      throw invalidConfigError(target, `Claude config exceeds ${MAX_CLAUDE_CONFIG_BYTES} bytes: ${target}`);
    }
    return raw;
  } catch (error) {
    if (error instanceof PersistentClaudeMcpError) throw error;
    throw unreadableConfigError(target, `cannot read ${target}: ${errorMessage(error)}`);
  } finally {
    closeSync(fd);
  }
}

function readClaudeConfigFileEffect(target: string): Effect.Effect<unknown, PersistentClaudeMcpError> {
  return Effect.gen(function* () {
    if (Result.isFailure(decodeSafeString(target))) {
      return yield* Effect.fail(unreadableConfigError(target, "invalid Claude config path"));
    }
    const raw = yield* Effect.try({
      try: () => readClaudeConfigRaw(target),
      catch: (error) =>
        error instanceof PersistentClaudeMcpError
          ? error
          : unreadableConfigError(target, `cannot read ${target}: ${errorMessage(error)}`),
    });
    if (raw === MISSING_CONFIG) return MISSING_CONFIG;
    return yield* Effect.try({
      try: (): unknown => JSON.parse(raw),
      catch: (error) => invalidConfigError(target, `invalid JSON in ${target}: ${errorMessage(error)}`),
    });
  });
}

function collectProjectStaleMcpKeysEffect(
  projects: unknown,
  source: string,
  found: string[],
): Effect.Effect<void, PersistentClaudeMcpError> {
  return Effect.gen(function* () {
    if (projects === undefined) return;
    const rec = decodePlainRecord(projects);
    if (Result.isFailure(rec)) {
      return yield* Effect.fail(invalidConfigError(source, `${source}: projects must be an object`, ["projects"]));
    }
    for (const [projectPath, projectCfg] of Object.entries(rec.success)) {
      const cfgRec = decodePlainRecord(projectCfg);
      if (Result.isFailure(cfgRec)) continue;
      yield* collectStaleMcpKeysEffect(cfgRec.success.mcpServers, `projects[${JSON.stringify(projectPath)}].mcpServers`, source, found);
    }
  });
}

export function assertPersistentClaudeMcpCleanEffect(
  target: string | JsonRecord,
): Effect.Effect<void, PersistentClaudeMcpError> {
  return Effect.gen(function* () {
    const decodedTarget = decodeString(target);
    const source = Result.isSuccess(decodedTarget) ? decodedTarget.success : "<memory>";
    const config = Result.isSuccess(decodedTarget) ? yield* readClaudeConfigFileEffect(decodedTarget.success) : target;
    if (config === MISSING_CONFIG) return;
    const rec = decodePlainRecord(config);
    if (Result.isFailure(rec)) {
      return yield* Effect.fail(invalidConfigError(source, `${source}: Claude config must be a JSON object`));
    }
    const found: string[] = [];
    yield* collectStaleMcpKeysEffect(rec.success.mcpServers, "mcpServers", source, found);
    yield* collectProjectStaleMcpKeysEffect(rec.success.projects, source, found);
    if (found.length > 0) {
      return yield* Effect.fail(
        new PersistentClaudeMcpError({
          code: "stale_persistent_mcp",
          source,
          keys: found,
          message: `stale persistent vulpine-report MCP registration in ${source}: ${found.join(", ")}; remove it before launching with session --mcp-config`,
        }),
      );
    }
  });
}

/** Fail closed if a Claude config object or file carries a stale persistent vulpine-report registration. */
export function assertPersistentClaudeMcpClean(target: string | JsonRecord): void {
  runSyncTyped(assertPersistentClaudeMcpCleanEffect(target));
}

export class SessionMcpConfigService extends Context.Service<
  SessionMcpConfigService,
  {
    readonly build: (options: SessionMcpConfigOptions) => Effect.Effect<SessionMcpConfigResult, SessionMcpConfigError>;
    readonly assertPersistentClaudeClean: (target: string | JsonRecord) => Effect.Effect<void, PersistentClaudeMcpError>;
  }
>()("vulpine/vulpine-report/SessionMcpConfigService") {}

export const sessionMcpConfigLive: Layer.Layer<SessionMcpConfigService> = Layer.succeed(SessionMcpConfigService, {
  build: buildSessionMcpConfigEffect,
  assertPersistentClaudeClean: assertPersistentClaudeMcpCleanEffect,
});
