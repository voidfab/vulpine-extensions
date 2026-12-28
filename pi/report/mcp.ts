// submit_task_report as a one-tool MCP server over stdio (newline-delimited JSON-RPC 2.0). Outside a herdr pane it lists
// no tool.
//
//   node report-mcp.mjs --kind claude|codex|opencode

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";
import { StringDecoder } from "node:string_decoder";
import {
  acceptReportEffect,
  ancestorArgs,
  type HarnessKind,
  harnessRuntimeLive,
  isEntryModule,
  kindArg,
  missionFromTexts,
  nextSeqEffect,
  saveHarnessReportEffect,
  SUBMIT_TASK_REPORT_DESCRIPTION,
  submitTaskReportJsonSchema,
} from "./harness.ts";
import { enabled, reportDir, reportStoreLive, roomFile, stageMissionFromEnv } from "./index.ts";

type JsonValue = string | number | boolean | null | undefined | readonly JsonValue[] | { [key: string]: JsonValue };
type JsonRecord = Record<string, JsonValue>;

export const MCP_SERVER_NAME = "vulpine-report";
export const MCP_SERVER_VERSION = "1.0.0";
/** Answered when a client names none (the 2025-06-18 revision). */
export const DEFAULT_PROTOCOL_VERSION = "2025-06-18";
export const MCP_TOOL_NAME = "submit_task_report";
export const MAX_MCP_LINE_BYTES = 1024 * 1024;
const PROTOCOL_VERSION_RE = /^[0-9A-Za-z._-]{1,64}$/;

type Json = JsonRecord;

export type ServerDeps = {
  env?: NodeJS.ProcessEnv;
  cwd?: () => string;
  /** The ancestors' argv text, nearest first (ps). */
  parentArgs?: () => Promise<string[]>;
  reportDir?: string;
  roomFile?: string;
};

export type SubmitReportOutcome = {
  readonly seq: number;
  readonly status: string;
  readonly room: "posted" | "not_posted";
  readonly latest: string;
};

export class ReportMcpError extends Data.TaggedError("ReportMcpError")<{
  readonly code: "not_in_pane" | "invalid_report" | "write_failed";
  readonly message: string;
}> {}

export type ReportMcpServer = {
  readonly handle: (msg: unknown) => Promise<Json | null>;
  readonly submitReport: (args: unknown) => Promise<{ ok: true; value: SubmitReportOutcome } | { ok: false; error: ReportMcpError }>;
};

export const McpRpcIdSchema = Schema.Union([Schema.String, Schema.Finite]);
export const McpProtocolVersionSchema = Schema.String.check(Schema.makeFilter((s) => PROTOCOL_VERSION_RE.test(s)));
const PlainRecordSchema = Schema.Record(Schema.String, Schema.Unknown);
const UnknownFromJsonSchema = Schema.fromJsonString(Schema.Unknown);

const decodeRpcId = Schema.decodeUnknownResult(McpRpcIdSchema);
const decodeProtocolVersion = Schema.decodeUnknownResult(McpProtocolVersionSchema);
const decodePlainRecord = Schema.decodeUnknownResult(PlainRecordSchema);
const decodeUnknownFromJson = Schema.decodeUnknownResult(UnknownFromJsonSchema);
const decodeString = Schema.decodeUnknownResult(Schema.String);

const mcpLiveLayer = Layer.merge(harnessRuntimeLive, reportStoreLive);

const ok = (id: unknown, result: unknown): Json => ({ jsonrpc: "2.0", id: /* SAFETY: JSON-RPC id is scalar or null */ id as JsonValue, result: /* SAFETY: JSON-RPC result payload is JSON-serializable */ result as JsonValue });
const fail = (id: unknown, code: number, message: string): Json => ({ jsonrpc: "2.0", id: /* SAFETY: JSON-RPC id is scalar or null */ id as JsonValue, error: { code, message } });
const text = (id: unknown, body: string, isError = false): Json => ok(id, { content: [{ type: "text", text: body }], ...(isError ? { isError: true } : {}) });

export function createServer(kind: HarnessKind, deps: ServerDeps = {}): ReportMcpServer {
  const env = deps.env ?? process.env;
  const inPane = enabled(env);
  const paneId = String(env.HERDR_PANE_ID ?? "");
  let seq: number | null = null;
  let mission: string | null | undefined;
  let submitQueue: Promise<void> = Promise.resolve();

  const missionFileEffect = (): Effect.Effect<string | null> =>
    Effect.gen(function* () {
      if (mission !== undefined) return mission;
      const fromEnv = stageMissionFromEnv(env);
      if (fromEnv) {
        mission = fromEnv;
        return mission;
      }
      const emptyArgs: string[] = [];
      const args = yield* Effect.tryPromise({
        try: () => (deps.parentArgs ?? (() => ancestorArgs()))(),
        catch: () => emptyArgs,
      }).pipe(Effect.catch(() => Effect.succeed(emptyArgs)));
      mission = missionFromTexts(args);
      return mission;
    });

  const submitReportEffect = (args: unknown): Effect.Effect<SubmitReportOutcome, ReportMcpError> =>
    Effect.gen(function* () {
      if (!inPane) {
        return yield* Effect.fail(
          new ReportMcpError({
            code: "not_in_pane",
            message: "report refused: not in a herdr pane (HERDR_ENV and HERDR_PANE_ID are unset), so there is no stage to report to",
          }),
        );
      }
      if (Result.isFailure(decodePlainRecord(args))) {
        return yield* Effect.fail(
          new ReportMcpError({ code: "invalid_report", message: "report refused: params must be an object" }),
        );
      }
      const file = yield* missionFileEffect();
      const dir = deps.reportDir ?? reportDir();
      const diskNext = yield* nextSeqEffect(paneId, file, dir);
      const next = seq === null ? diskNext : Math.max(diskNext, seq + 1);
      const report = yield* acceptReportEffect(args, {
        kind,
        carrier: "mcp",
        pane_id: paneId,
        cwd: (deps.cwd ?? (() => process.cwd()))(),
        mission_file: file,
        seq: next,
      }).pipe(
        Effect.mapError((err) => new ReportMcpError({ code: "invalid_report", message: `report refused: ${err.message}` })),
      );
      const saved = yield* saveHarnessReportEffect(report, dir, deps.roomFile ?? roomFile()).pipe(
        Effect.mapError((err) => new ReportMcpError({ code: "write_failed", message: `report not saved: ${err.message}` })),
      );
      seq = next;
      return { seq: next, status: report.status, room: saved.room, latest: saved.latest };
    }).pipe(Effect.provide(mcpLiveLayer));

  async function submitReportImpl(args: unknown): Promise<{ ok: true; value: SubmitReportOutcome } | { ok: false; error: ReportMcpError }> {
    const outcome = await Effect.runPromise(Effect.result(submitReportEffect(args)));
    return Result.isSuccess(outcome) ? { ok: true, value: outcome.success } : { ok: false, error: outcome.failure };
  }

  function submitReport(args: unknown): Promise<{ ok: true; value: SubmitReportOutcome } | { ok: false; error: ReportMcpError }> {
    const run = submitQueue.then(() => submitReportImpl(args));
    submitQueue = run.then(
      () => undefined,
      () => {
        /* REASON: caller receives rejection from run; queue tail resets so subsequent submissions proceed */
        return undefined;
      },
    );
    return run;
  }

  async function submit(id: unknown, args: unknown): Promise<Json> {
    const res = await submitReport(args);
    if (!res.ok) return text(id, res.error.message, true);
    return text(
      id,
      `report ${res.value.seq} recorded (${res.value.status}).${res.value.room === "posted" ? "" : " (the room line was not posted)"}`,
    );
  }

  function handleInitialize(rawId: string | number, rawParams: unknown): Json {
    const paramsRec = decodePlainRecord(rawParams);
    const rawVer = Result.isSuccess(paramsRec) ? paramsRec.success.protocolVersion : undefined;
    const verDecoded = decodeProtocolVersion(rawVer);
    const protocolVersion = Result.isSuccess(verDecoded) ? verDecoded.success : DEFAULT_PROTOCOL_VERSION;
    return ok(rawId, {
      protocolVersion,
      capabilities: { tools: {} },
      serverInfo: { name: MCP_SERVER_NAME, version: MCP_SERVER_VERSION },
      instructions: inPane ? "When your mission is finished, blocked or stopped short, call submit_task_report once." : "Not in a herdr pane: no tools.",
    });
  }

  async function handleToolsCall(rawId: string | number, rawParams: unknown): Promise<Json> {
    const paramsRec = decodePlainRecord(rawParams);
    if (Result.isFailure(paramsRec)) return fail(rawId, -32602, "invalid params");
    const toolName = paramsRec.success.name;
    if (toolName !== MCP_TOOL_NAME) return fail(rawId, -32602, `unknown tool ${String(toolName)}`);
    const rawArgs = paramsRec.success.arguments;
    const args = rawArgs === undefined ? {} : rawArgs;
    if (Result.isFailure(decodePlainRecord(args))) return fail(rawId, -32602, "invalid arguments: expected object");
    return submit(rawId, args);
  }

  /** One JSON-RPC message in, its answer out (null for a notification). */
  async function handle(msg: unknown): Promise<Json | null> {
    const msgRec = decodePlainRecord(msg);
    if (Result.isFailure(msgRec)) return fail(null, -32600, "invalid request");
    const obj = msgRec.success;
    const hasOwnId = Object.hasOwn(obj, "id");
    const rawId = obj.id;
    const hasExplicitId = hasOwnId && rawId !== undefined;
    const decodedId = decodeRpcId(rawId);
    if (hasExplicitId && Result.isFailure(decodedId)) return fail(null, -32600, "invalid request id");
    const validId = hasExplicitId && Result.isSuccess(decodedId) ? decodedId.success : null;
    const decodedMethod = decodeString(obj.method);
    if ((Object.hasOwn(obj, "jsonrpc") && obj.jsonrpc !== "2.0") || Result.isFailure(decodedMethod)) {
      return validId !== null ? fail(validId, -32600, "invalid request") : hasOwnId ? fail(null, -32600, "invalid request") : null;
    }
    if (validId === null) return null; // notifications/initialized, cancelled, …
    const rawMethod = decodedMethod.success;
    const rawParams = obj.params;
    if (rawMethod === "initialize") return handleInitialize(validId, rawParams);
    if (rawMethod === "ping") return ok(validId, {});
    if (rawMethod === "tools/list") {
      return ok(validId, {
        tools: inPane ? [{ name: MCP_TOOL_NAME, description: SUBMIT_TASK_REPORT_DESCRIPTION, inputSchema: submitTaskReportJsonSchema() }] : [],
      });
    }
    if (rawMethod === "tools/call") return handleToolsCall(validId, rawParams);
    return fail(validId, -32601, `method not found: ${rawMethod}`);
  }

  return { handle, submitReport };
}

function handleMcpMessageEffect(
  rawOrMessage: string | unknown,
  server: ReportMcpServer,
): Effect.Effect<Json | null> {
  return Effect.gen(function* () {
    const asText = decodeString(rawOrMessage);
    if (Result.isSuccess(asText)) {
      const raw = asText.success;
      if (Buffer.byteLength(raw, "utf8") > MAX_MCP_LINE_BYTES) {
        return fail(null, -32600, "request exceeds size cap");
      }
      if (!raw.trim()) return null;
      const decoded = decodeUnknownFromJson(raw);
      if (Result.isFailure(decoded)) return fail(null, -32700, "parse error");
      return yield* Effect.promise(() => server.handle(decoded.success));
    }
    return yield* Effect.promise(() => server.handle(rawOrMessage));
  });
}

/** Parse (when given a raw JSON line) and dispatch a single JSON-RPC 2.0 MCP message. */
export async function handleMcpMessage(
  rawOrMessage: string | unknown,
  serverOrOpts?: ReportMcpServer | { readonly kind?: HarnessKind; readonly deps?: ServerDeps },
): Promise<Json | null> {
  const server: ReportMcpServer =
    serverOrOpts && typeof serverOrOpts === "object" && "handle" in serverOrOpts
      ? serverOrOpts
      : createServer(serverOrOpts?.kind ?? "claude", serverOrOpts?.deps);
  return Effect.runPromise(handleMcpMessageEffect(rawOrMessage, server));
}

export class VulpineReportMcp extends Context.Service<
  VulpineReportMcp,
  {
    readonly handleMessage: (rawOrMessage: string | unknown) => Effect.Effect<Json | null>;
    readonly submitReport: (args: unknown) => Effect.Effect<SubmitReportOutcome, ReportMcpError>;
  }
>()("vulpine/vulpine-report/VulpineReportMcp") {}

export function vulpineReportMcpLayer(kind: HarnessKind, deps: ServerDeps = {}): Layer.Layer<VulpineReportMcp> {
  return Layer.sync(VulpineReportMcp, () => {
    const server = createServer(kind, deps);
    return {
      handleMessage: (rawOrMessage) => handleMcpMessageEffect(rawOrMessage, server),
      submitReport: (args) =>
        Effect.gen(function* () {
          const res = yield* Effect.promise(() => server.submitReport(args));
          if (!res.ok) return yield* Effect.fail(res.error);
          return res.value;
        }),
    };
  });
}

/** Serve stdin until it closes; one answer line per request, in order, with bounded line buffering. */
export async function serve(
  kind: HarnessKind,
  input: NodeJS.ReadableStream = process.stdin,
  output: NodeJS.WritableStream = process.stdout,
  deps: ServerDeps = {},
): Promise<void> {
  const server = createServer(kind, deps);
  const decoder = new StringDecoder("utf8");
  let buf = "";
  let bufBytes = 0;
  let droppingLine = false;
  const emit = async (line: string): Promise<void> => {
    const answer = await handleMcpMessage(line, server);
    if (answer) output.write(`${JSON.stringify(answer)}\n`);
  };
  const processText = async (textPart: string): Promise<void> => {
    let cursor = 0;
    while (cursor < textPart.length) {
      const nl = textPart.indexOf("\n", cursor);
      if (nl < 0) {
        if (!droppingLine) {
          const piece = textPart.slice(cursor);
          const pieceBytes = Buffer.byteLength(piece, "utf8");
          if (bufBytes + pieceBytes > MAX_MCP_LINE_BYTES) {
            buf = "";
            bufBytes = 0;
            droppingLine = true;
            output.write(`${JSON.stringify(fail(null, -32600, "request exceeds size cap"))}\n`);
          } else {
            buf += piece;
            bufBytes += pieceBytes;
          }
        }
        break;
      }
      const part = textPart.slice(cursor, nl);
      cursor = nl + 1;
      if (droppingLine) {
        droppingLine = false;
        continue;
      }
      const partBytes = Buffer.byteLength(part, "utf8");
      if (bufBytes + partBytes > MAX_MCP_LINE_BYTES) {
        buf = "";
        bufBytes = 0;
        output.write(`${JSON.stringify(fail(null, -32600, "request exceeds size cap"))}\n`);
        continue;
      }
      const line = `${buf}${part}`;
      buf = "";
      bufBytes = 0;
      await emit(line);
    }
  };
  for await (const chunk of input) {
    const textPart = Buffer.isBuffer(chunk) ? decoder.write(chunk) : String(chunk);
    if (textPart) await processText(textPart);
  }
  const tail = decoder.end();
  if (tail) await processText(tail);
  if (!droppingLine && buf.trim()) await emit(buf);
}

if (isEntryModule(import.meta.url)) {
  const kind = kindArg("--kind");
  if (!kind) {
    process.stderr.write("usage: vulpine-report-mcp --kind claude|codex|opencode\n");
    process.exit(64);
  }
  await serve(kind);
}
