import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { existsSync, mkdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import path, { join } from "node:path";
import { createServer, VulpineReportMcp, vulpineReportMcpLayer, handleMcpMessage, MCP_SERVER_NAME } from "./mcp.ts";
import { reportLineFrom } from "./harness.ts";
import {
  assertPersistentClaudeMcpClean,
  buildSessionMcpConfig,
  claudeMcpArgs,
  PersistentClaudeMcpError,
} from "./session_mcp_config.ts";
import { fixtureDir, realTool, removeFixture, runChild, runSync } from "../testkit/process-runner.ts";

const HERE = path.dirname(new URL(import.meta.url).pathname);
const REPO_ROOT = path.resolve(HERE, "..", "..", "..");
const NODE = realTool("node");

let ROOT = "";
let REPORTS = "";
let MISSIONS = "";
let WORK = "";
let MISSION = "";
let BUNDLE = "";

beforeAll(() => {
  ROOT = fixtureDir("vulpine-report-mcp");
  REPORTS = join(ROOT, "agent-reports");
  MISSIONS = join(ROOT, "herdr-missions");
  WORK = join(ROOT, "work");
  for (const d of [MISSIONS, WORK]) mkdirSync(d, { recursive: true });
  MISSION = join(MISSIONS, "review-1-abc.md");
  writeFileSync(MISSION, "Objective: review the change\n");
  writeFileSync(join(MISSIONS, "review-1-abc.goal.json"), JSON.stringify({ schema: "herdr.goal/v1", objective: "review the change", acceptance: ["tests pass"] }));
  BUNDLE = join(ROOT, "bundle", "vulpine-report-mcp.mjs");
  const built = runSync(realTool("bun")!, ["build", join(HERE, "mcp.ts"), "--target", "node", "--outfile", BUNDLE], { cwd: REPO_ROOT });
  if (built.status !== 0) throw new Error(`bun build failed: ${built.stderr}`);
});

afterAll(() => {
  if (ROOT) removeFixture(ROOT);
});

const PANE_ENV = { HERDR_ENV: "1", HERDR_PANE_ID: "w2:p3", HOME: "/nonexistent-home" };
const POINTER = () => `claude Your mission is in the file ${MISSION} — read it in full`;

function server(env: Record<string, string> = PANE_ENV, kind: "claude" | "codex" | "opencode" = "claude") {
  return createServer(kind, { env, cwd: () => WORK, parentArgs: async () => [POINTER()], reportDir: REPORTS, roomFile: join(ROOT, "room.jsonl") });
}

const call = (id: number, args: unknown) => ({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "submit_task_report", arguments: args } });
const GOOD = { status: "done", summary: "Reviewed the change; the tests pass.", evidence: [{ kind: "tests-run", text: "bun test: 12 pass" }], verdict: "ACCEPT" };

describe("the MCP handshake", () => {
  test("initialize answers with the client's protocol version and a tools capability", async () => {
    const out: any = await server().handle({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "claude-code", version: "2" } } });
    expect(out.id).toBe(1);
    expect(out.result.protocolVersion).toBe("2025-06-18");
    expect(out.result.capabilities).toEqual({ tools: {} });
    expect(out.result.serverInfo.name).toBe(MCP_SERVER_NAME);
  });

  test("a notification gets no answer; an unknown method is -32601; ping is empty", async () => {
    const s = server();
    expect(await s.handle({ jsonrpc: "2.0", method: "notifications/initialized" })).toBeNull();
    expect((/* SAFETY: test fixture narrows runtime value to asserted type */ (await s.handle({ jsonrpc: "2.0", id: 7, method: "resources/list" })) as any).error.code).toBe(-32601);
    expect((/* SAFETY: test fixture narrows runtime value to asserted type */ (await s.handle({ jsonrpc: "2.0", id: 8, method: "ping" })) as any).result).toEqual({});
  });

  test("in a pane it lists ONE tool, submit_task_report, with vulpine-report's enums", async () => {
    const out: any = await server().handle({ jsonrpc: "2.0", id: 2, method: "tools/list" });
    expect(out.result.tools.map((t: any) => t.name)).toEqual(["submit_task_report"]);
    const schema = out.result.tools[0].inputSchema;
    expect(schema.properties.status.enum).toEqual(["done", "blocked", "incomplete"]);
    expect(schema.properties.evidence.items.properties.kind.enum).toContain("review-verdict");
    expect(schema.required).toEqual(["status", "summary"]);
  });

  test("outside a pane (an interactive session) it lists no tool and refuses a call", async () => {
    const s = server({ HOME: "/nonexistent-home" });
    expect((/* SAFETY: test fixture narrows runtime value to asserted type */ (await s.handle({ jsonrpc: "2.0", id: 3, method: "tools/list" })) as any).result.tools).toEqual([]);
    const out: any = await s.handle(call(4, GOOD));
    expect(out.result.isError).toBe(true);
    expect(out.result.content[0].text).toContain("not in a herdr pane");
  });
});

describe("submit_task_report", () => {
  test("a valid call writes the same agent-reports record a pi report is, naming the harness", async () => {
    const out: any = await server().handle(call(5, GOOD));
    expect(out.result.isError).toBeUndefined();
    expect(out.result.content[0].text).toContain("report 1 recorded (done)");
    const file = join(REPORTS, "w2_p3.json");
    expect(statSync(file).mode & 0o777).toBe(0o600);
    const report = JSON.parse(readFileSync(file, "utf8"));
    expect(report.schema).toBe("vulpine.agent-report/v1");
    expect(report.pane_id).toBe("w2:p3");
    expect(report.agent).toBe("claude");
    expect(report.agent_kind).toBe("claude");
    expect(report.carrier).toBe("mcp");
    expect(report.mission_file).toBe(MISSION);
    expect(report.mission).toBe("review-1-abc");
    expect(report.goal.objective).toBe("review the change");
    expect(report.review_verdict).toBe("ACCEPT");
    expect(report.evidence[0]).toEqual({ kind: "review-verdict", text: "ACCEPT" });
    expect(report.cwd).toBe(WORK);
    expect(report.run_evidence).toBeUndefined();
    const room = readFileSync(join(ROOT, "room.jsonl"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
    expect(room.at(-1).from).toBe("claude:w2:p3");
    const byMission = readFileSync(join(REPORTS, "by-mission", "review-1-abc.jsonl"), "utf8").trim().split("\n");
    expect(byMission.length).toBeGreaterThanOrEqual(1);
  });

  test("a second call in the same session counts on; a fresh server for the same mission reads the seq back", async () => {
    const s = server(PANE_ENV, "codex");
    await s.handle(call(6, { status: "incomplete", summary: "Half of the review is written." }));
    const report = JSON.parse(readFileSync(join(REPORTS, "w2_p3.json"), "utf8"));
    expect(report.seq).toBe(2);
    expect(report.agent).toBe("codex");
    expect(report.first_report).toBe(false);
  });

  test("vulpine-report's validator refuses what a pi report would refuse, and nothing is written", async () => {
    const before = readFileSync(join(REPORTS, "w2_p3.json"), "utf8");
    for (const bad of [{ status: "done", summary: "done" }, { status: "done", summary: "Fixed it." }, { status: "blocked", summary: "Waiting." }, { status: "won", summary: "x" }, { status: "done", summary: "ok then", evidence: [{ kind: "vibes", text: "x" }] }]) {
      const out: any = await server().handle(call(9, bad));
      expect(out.result.isError).toBe(true);
      expect(out.result.content[0].text).toStartWith("report refused: ");
    }
    expect(readFileSync(join(REPORTS, "w2_p3.json"), "utf8")).toBe(before);
  });

  test("another tool name is an error, not a report", async () => {
    const out: any = await server().handle({ jsonrpc: "2.0", id: 10, method: "tools/call", params: { name: "rm_rf", arguments: {} } });
    expect(out.error.code).toBe(-32602);
  });
});

describe("REPORT: lines", () => {
  test("the last REPORT: line of a message is the report; prose and broken JSON are not", () => {
    expect(reportLineFrom('All good.\nREPORT: {"status":"done","summary":"x"}')).toEqual({ status: "done", summary: "x" });
    expect(reportLineFrom('REPORT: {"status":"blocked"}\nmore\n`REPORT: {"status":"done"}`')).toEqual({ status: "done" });
    expect(reportLineFrom("REPORT: done")).toBeNull();
    expect(reportLineFrom("REPORT: {broken")).toBeNull();
    expect(reportLineFrom(undefined)).toBeNull();
  });
});

describe.skipIf(NODE === null)("the bundle over stdio (node, as the harness config runs it)", () => {
  test("initialize, tools/list and a call answer one JSON line each; a report lands", async () => {
    const reports = join(ROOT, "stdio-reports");
    const env: NodeJS.ProcessEnv = { PATH: "/usr/bin:/bin", HOME: join(ROOT, "home"), HERDR_ENV: "1", HERDR_PANE_ID: "w5:p1", VULPINE_AGENT_REPORT_DIR: reports, VULPINE_ROOM_FILE: join(ROOT, "stdio-room.jsonl") };
    const lines = [
      { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "codex", version: "0" } } },
      { jsonrpc: "2.0", method: "notifications/initialized" },
      { jsonrpc: "2.0", id: 2, method: "tools/list" },
      call(3, { status: "blocked", summary: "Blocked on a missing fixture.", blocked_on: "the fixture file" }),
    ];
    const out = await new Promise<string>((resolve, reject) => {
      const child = runChild(NODE!, [BUNDLE, "--kind", "opencode"], { env, cwd: WORK });
      let stdout = "";
      child.stdout!.on("data", (d) => (stdout += d));
      child.on("error", reject);
      child.on("close", () => resolve(stdout));
      child.stdin!.end(lines.map((l) => JSON.stringify(l)).join("\n") + "\n");
    });
    const answers = out.trim().split("\n").map((l) => JSON.parse(l));
    expect(answers.map((a) => a.id)).toEqual([1, 2, 3]);
    expect(answers[1].result.tools).toHaveLength(1);
    expect(answers[2].result.content[0].text).toContain("recorded (blocked)");
    const report = JSON.parse(readFileSync(join(reports, "w5_p1.json"), "utf8"));
    expect(report.agent).toBe("opencode");
    expect(report.blocked_on).toBe("the fixture file");
  });

  test("a bad --kind exits 64 with a usage line", () => {
    const done = runSync(NODE!, [BUNDLE, "--kind", "pi"], { env: { PATH: "/usr/bin:/bin" }, input: "" });
    expect(done.status).toBe(64);
    expect(done.stderr).toContain("--kind claude|codex|opencode");
  });
});

describe("handleMcpMessage & Effect service", () => {
  test("malformed JSON returns -32700 and non-object arguments return -32602 with request-id correlation", async () => {
    const s = server();
    const parseErr: any = await handleMcpMessage("{not-json", s);
    expect(parseErr).toEqual({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
    const badArgs: any = await handleMcpMessage({ jsonrpc: "2.0", id: "req-42", method: "tools/call", params: { name: "submit_task_report", arguments: "plain text fallback" } }, s);
    expect(badArgs.id).toBe("req-42");
    expect(badArgs.error.code).toBe(-32602);
  });

  test("VulpineReportMcp Effect v4 service records valid reports and rejects invalid ones", async () => {
    const effectReports = join(ROOT, "effect-reports");
    const layer = vulpineReportMcpLayer("claude", {
      env: PANE_ENV,
      cwd: () => WORK,
      parentArgs: async () => [POINTER()],
      reportDir: effectReports,
      roomFile: join(ROOT, "effect-room.jsonl"),
    });
    const listOut: any = await Effect.runPromise(
      Effect.gen(function* () {
        const svc = yield* VulpineReportMcp;
        return yield* svc.handleMessage(JSON.stringify({ jsonrpc: "2.0", id: 11, method: "tools/list" }));
      }).pipe(Effect.provide(layer)),
    );
    expect(listOut.id).toBe(11);
    expect(listOut.result.tools.map((t: any) => t.name)).toEqual(["submit_task_report"]);

    const submitted = await Effect.runPromise(
      Effect.gen(function* () {
        const svc = yield* VulpineReportMcp;
        return yield* svc.submitReport(GOOD);
      }).pipe(Effect.provide(layer)),
    );
    expect(submitted.status).toBe("done");
    expect(existsSync(join(effectReports, "w2_p3.json"))).toBe(true);
  });
});

describe("session_mcp_config", () => {
  test("buildSessionMcpConfig writes a 0o600 file and formats claude, codex and opencode entries", async () => {
    const sessionDir = join(ROOT, "session-cfg");
    const staged = await buildSessionMcpConfig({
      dir: sessionDir,
      kind: "claude",
      serverScript: BUNDLE,
      command: "node",
      env: { HERDR_ENV: "1", HERDR_PANE_ID: "w2:p3" },
    });
    expect(statSync(staged.configPath).mode & 0o777).toBe(0o600);
    expect(staged.claudeArgs).toEqual(claudeMcpArgs(staged.configPath));
    expect(staged.claudeArgs).toEqual(["--mcp-config", staged.configPath]);

    const onDisk = JSON.parse(readFileSync(staged.configPath, "utf8"));
    expect(onDisk).toEqual(staged.claudeConfig);
    expect(onDisk.mcpServers["vulpine-report"]).toEqual({
      type: "stdio",
      command: "node",
      args: [BUNDLE, "--kind", "claude"],
      env: { HERDR_ENV: "1", HERDR_PANE_ID: "w2:p3" },
    });

    expect(staged.codexEntry.command).toBe("node");
    expect(staged.codexEntry.args).toEqual([BUNDLE, "--kind", "codex"]);
    expect(staged.codexEntry.env_vars).toContain("HERDR_PANE_ID");
    expect(staged.codexToml).toContain("[mcp_servers.vulpine_report]");
    expect(staged.codexToml).toContain("--kind");

    expect(staged.opencodeConfig.mcp["vulpine-report"]).toEqual({
      type: "local",
      command: ["node", BUNDLE, "--kind", "opencode"],
      enabled: true,
      environment: { HERDR_ENV: "1", HERDR_PANE_ID: "w2:p3" },
    });

    await staged.cleanup();
    expect(existsSync(staged.configPath)).toBe(false);
  });

  test("assertPersistentClaudeMcpClean accepts clean configs and fails closed on stale vulpine-report registrations", () => {
    expect(() => assertPersistentClaudeMcpClean({})).not.toThrow();
    expect(() => assertPersistentClaudeMcpClean({ mcpServers: { unrelated: { command: "node", args: ["other.mjs"] } } })).not.toThrow();
    expect(() => assertPersistentClaudeMcpClean(join(ROOT, "does-not-exist.json"))).not.toThrow();

    for (const stale of [
      { mcpServers: { "vulpine-report": { command: "node", args: ["mcp.mjs"] } } },
      { mcpServers: { vulpine_report: { command: "node", args: ["mcp.mjs"] } } },
      { projects: { "/repo": { mcpServers: { "vulpine-report": { command: "node" } } } } },
      { mcpServers: { legacy_alias: { command: "node", args: ["/share/vulpine-report-mcp.mjs"] } } },
    ]) {
      let caught: unknown;
      try {
        assertPersistentClaudeMcpClean(stale);
      } catch (error) {
        caught = error;
      }
      expect(caught).toBeInstanceOf(PersistentClaudeMcpError);
      expect((/* SAFETY: test fixture narrows runtime value to asserted type */ caught as PersistentClaudeMcpError)._tag).toBe("PersistentClaudeMcpError");
      expect((/* SAFETY: test fixture narrows runtime value to asserted type */ caught as PersistentClaudeMcpError).code).toBe("stale_persistent_mcp");
    }

    const badFile = join(ROOT, "bad-claude.json");
    writeFileSync(badFile, "{not-valid-json");
    expect(() => assertPersistentClaudeMcpClean(badFile)).toThrow(PersistentClaudeMcpError);

    const staleFile = join(ROOT, "stale-claude.json");
    writeFileSync(staleFile, JSON.stringify({ mcpServers: { "vulpine-report": { command: "node" } } }));
    expect(() => assertPersistentClaudeMcpClean(staleFile)).toThrow(PersistentClaudeMcpError);

    const symFile = join(ROOT, "sym-claude.json");
    symlinkSync(staleFile, symFile);
    expect(() => assertPersistentClaudeMcpClean(symFile)).toThrow(PersistentClaudeMcpError);
  });
});
