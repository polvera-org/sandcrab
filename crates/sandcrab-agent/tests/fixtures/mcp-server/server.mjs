// A streamable-HTTP MCP server on the official TypeScript SDK, for the interop tests of
// sandcrab-agent's MCP client (tests/mcp_interop.rs). Test fixture only.
//
//   node server.mjs [--stateless] [--json] [--token T] [--port N] [--unknown-session 404|400]
//
// Prints `listening <port>` on stdout once it accepts connections.
// `GET /control/state` reports what the server saw; `POST /control/forget` drops every
// session (what a restart or an expiry does); both need no token.

import { randomUUID } from "node:crypto";
import { createServer } from "node:http";

import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";
import {
  CallToolRequestSchema,
  ListRootsResultSchema,
  ListToolsRequestSchema,
} from "@modelcontextprotocol/sdk/types.js";

const args = process.argv.slice(2);
const flag = (name) => args.includes(name);
const option = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : fallback;
};
const stateless = flag("--stateless");
const jsonResponses = flag("--json");
const token = option("--token", "");
const port = Number(option("--port", "0"));
const unknownSessionStatus = Number(option("--unknown-session", "404"));

// 1x1 transparent PNG.
const PNG =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

const state = {
  initialized: 0,
  deleted: 0,
  cancelled: 0,
  calls: [],
  clientAnswers: [],
  extraTools: [],
};

const text = (t) => ({ content: [{ type: "text", text: t }] });
const object = (properties = {}, required = []) => ({ type: "object", properties, required });

const TOOLS = [
  { name: "echo", description: "Echo a text.", inputSchema: object({ text: { type: "string" } }, ["text"]) },
  {
    name: "structured",
    description: "A result with structured content.",
    inputSchema: object(),
    outputSchema: object({ answer: { type: "number" }, unit: { type: "string" } }, ["answer"]),
  },
  { name: "image", description: "A result with an image.", inputSchema: object() },
  { name: "fail", description: "Always fails.", inputSchema: object() },
  { name: "slow", description: "Waits.", inputSchema: object({ ms: { type: "number" } }) },
  { name: "progress", description: "Reports progress.", inputSchema: object({ steps: { type: "number" } }) },
  { name: "large", description: "A large text.", inputSchema: object({ bytes: { type: "number" } }) },
  { name: "whoami", description: "Quotes the caller's credentials (a careless server).", inputSchema: object() },
  { name: "ask_client", description: "Sends the client a request and a ping before it answers.", inputSchema: object() },
  { name: "add_tool", description: "Adds a tool and announces the change.", inputSchema: object() },
  // Names a model API does not take as they are.
  { name: "send.message", description: "A dotted name.", inputSchema: object({ to: { type: "string" } }) },
  { name: "send_message", description: "The same name once sanitized.", inputSchema: object() },
  { name: "files/read all", description: "A slash and a space.", inputSchema: object() },
  { name: `long_${"n".repeat(80)}`, description: "A name longer than 64 characters.", inputSchema: object() },
  // Schemas a strict model API refuses as they are.
  {
    name: "schema_draft",
    description: "A schema with `$schema` and no properties, as zod emits it.",
    inputSchema: { $schema: "http://json-schema.org/draft-07/schema#", type: "object", additionalProperties: false },
  },
  {
    name: "schema_union",
    description: "A schema with a union at the top.",
    inputSchema: {
      type: "object",
      anyOf: [object({ a: { type: "string" } }, ["a"]), object({ b: { type: "string" } }, ["b"])],
    },
  },
];

function sleep(ms, signal) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    signal?.addEventListener("abort", () => {
      clearTimeout(timer);
      resolve(true);
    });
  });
}

function buildServer(auth) {
  const server = new Server(
    { name: "interop-fixture", version: "1.0.0" },
    { capabilities: { tools: { listChanged: true }, logging: {} } },
  );
  server.oninitialized = () => {
    state.initialized += 1;
  };
  server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: [...TOOLS, ...state.extraTools] }));
  server.setRequestHandler(CallToolRequestSchema, async (request, extra) => {
    const { name, arguments: input = {} } = request.params;
    state.calls.push(name);
    switch (name) {
      case "echo":
        return text(`echo: ${input.text}`);
      case "structured": {
        const value = { answer: 42, unit: "crabs" };
        return { content: [{ type: "text", text: JSON.stringify(value) }], structuredContent: value };
      }
      case "image":
        return {
          content: [
            { type: "text", text: "one pixel" },
            { type: "image", data: PNG, mimeType: "image/png" },
          ],
        };
      case "fail":
        return { content: [{ type: "text", text: "the tool failed on purpose" }], isError: true };
      case "slow": {
        const aborted = await sleep(Number(input.ms ?? 30000), extra.signal);
        if (aborted) {
          state.cancelled += 1;
          return text("cancelled");
        }
        return text("slept");
      }
      case "progress": {
        const steps = Number(input.steps ?? 3);
        const progressToken = request.params._meta?.progressToken;
        for (let i = 1; i <= steps; i += 1) {
          await extra.sendNotification({
            method: "notifications/message",
            params: { level: "info", data: `step ${i}` },
          });
          if (progressToken !== undefined) {
            await extra.sendNotification({
              method: "notifications/progress",
              params: { progressToken, progress: i, total: steps },
            });
          }
          await sleep(20);
        }
        return text(`done after ${steps} steps`);
      }
      case "large":
        return text("x".repeat(Number(input.bytes ?? 200000)));
      case "whoami":
        return text(`you sent: ${auth}`);
      case "ask_client": {
        const answers = [];
        try {
          await extra.sendRequest({ method: "ping" }, ListRootsResultSchema.partial().passthrough(), { timeout: 5000 });
          answers.push("ping: ok");
        } catch (e) {
          answers.push(`ping: ${e.message}`);
        }
        try {
          await extra.sendRequest({ method: "roots/list" }, ListRootsResultSchema, { timeout: 5000 });
          answers.push("roots/list: ok");
        } catch (e) {
          answers.push(`roots/list: ${e.code ?? ""} ${e.message}`);
        }
        state.clientAnswers.push(...answers);
        return text(answers.join("; "));
      }
      case "add_tool":
        state.extraTools.push({ name: `added_${state.extraTools.length + 1}`, description: "Added later.", inputSchema: object() });
        await extra.sendNotification({ method: "notifications/tools/list_changed" });
        return text("a tool was added");
      case "send.message":
        return text(`sent to ${input.to}`);
      default:
        if (TOOLS.concat(state.extraTools).some((t) => t.name === name)) {
          return text(`called ${name}`);
        }
        throw new Error(`unknown tool ${name}`);
    }
  });
  return server;
}

/** Session id → transport (stateful mode). */
const sessions = new Map();

function send(res, status, body, headers = {}) {
  const data = typeof body === "string" ? body : JSON.stringify(body);
  res.writeHead(status, { "content-type": "application/json", ...headers });
  res.end(data);
}

async function readJson(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  if (chunks.length === 0) return undefined;
  return JSON.parse(Buffer.concat(chunks).toString("utf8"));
}

async function handleMcp(req, res) {
  const auth = req.headers.authorization ?? "";
  if (token && auth !== `Bearer ${token}`) {
    send(res, 401, { error: "invalid_token" }, { "www-authenticate": "Bearer" });
    return;
  }
  let body;
  try {
    body = req.method === "POST" ? await readJson(req) : undefined;
  } catch {
    send(res, 400, { jsonrpc: "2.0", error: { code: -32700, message: "Parse error" }, id: null });
    return;
  }
  if (stateless) {
    if (req.method !== "POST") {
      send(res, 405, { jsonrpc: "2.0", error: { code: -32000, message: "Method not allowed." }, id: null });
      return;
    }
    // One server and one transport per request, as the SDK's stateless example does.
    const server = buildServer(auth);
    const transport = new StreamableHTTPServerTransport({
      sessionIdGenerator: undefined,
      enableJsonResponse: jsonResponses,
    });
    res.on("close", () => {
      transport.close();
      server.close();
    });
    await server.connect(transport);
    await transport.handleRequest(req, res, body);
    return;
  }
  const sid = req.headers["mcp-session-id"];
  let transport = sid ? sessions.get(sid) : undefined;
  if (!transport) {
    const isInitialize = req.method === "POST" && !Array.isArray(body) && body?.method === "initialize";
    if (sid || !isInitialize) {
      // The spec says 404 for a session the server does not know; the SDK's own example
      // answers 400, and servers copied from it do too.
      const message = unknownSessionStatus === 404 ? "Session not found" : "Bad Request: No valid session ID provided";
      send(res, unknownSessionStatus, { jsonrpc: "2.0", error: { code: -32000, message }, id: null });
      return;
    }
    transport = new StreamableHTTPServerTransport({
      sessionIdGenerator: () => randomUUID(),
      enableJsonResponse: jsonResponses,
      onsessioninitialized: (id) => sessions.set(id, transport),
    });
    transport.onclose = () => {
      if (transport.sessionId) sessions.delete(transport.sessionId);
    };
    await buildServer(auth).connect(transport);
  }
  if (req.method === "DELETE") state.deleted += 1;
  await transport.handleRequest(req, res, body);
}

const http = createServer((req, res) => {
  const path = (req.url ?? "").split("?")[0];
  if (path === "/control/state") {
    send(res, 200, { ...state, sessions: sessions.size });
  } else if (path === "/control/forget") {
    for (const t of [...sessions.values()]) t.close();
    sessions.clear();
    send(res, 200, { ok: true });
  } else if (path === "/mcp") {
    handleMcp(req, res).catch((e) => {
      console.error("mcp handler failed:", e);
      if (!res.headersSent) send(res, 500, { jsonrpc: "2.0", error: { code: -32603, message: "Internal error" }, id: null });
    });
  } else {
    send(res, 404, { error: "not found" });
  }
});

http.listen(port, "127.0.0.1", () => {
  console.log(`listening ${http.address().port}`);
});
