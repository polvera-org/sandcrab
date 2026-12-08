// Throwaway stub of a Responses API for spike #22. Canned answers only: no model, no sandbox.
//
// The item shape for the sandbox tool call is picked by the path prefix, so one stub serves both:
//   /ext/v1/...   sandbox call as an extension item  {"type": "sandcrab:tool_call", ...}, streamed with an
//                 extension event `sandcrab:tool_call.output.delta`
//   /extq/v1/...  the same item, streamed with core events only (output_item.added / .done)
//   /mcp/v1/...   sandbox call as an SDK-known item  {"type": "mcp_call", "server_label": "sandcrab", ...},
//                 streamed with the SDK-known response.mcp_call.* events
//   /mcpx/v1/...  the same mcp_call, plus one `sandcrab:tool_call.output.delta` event (isolates the event)
//
// Routes: POST /responses (JSON, SSE, background), GET /responses/{id} (JSON or SSE replay with
// starting_after), POST /responses/{id}/cancel, GET /_log (every request body seen, for the scripts).
//
// Canned turns:
//   - input holds a function_call_output    -> one assistant message ("It is sunny in Lisbon.")
//   - tools name the caller's function       -> sandbox call + function_call get_weather
//   - otherwise                              -> sandbox call + assistant message ("Listed 2 files.")
//
// Usage: node stub.mjs <port>

import http from "node:http";

const port = Number(process.argv[2] ?? 8787);
const responses = new Map(); // id -> { response, events, shape }
const log = [];
let next = 1;

const SANDBOX_OUTPUT = "README.md\nsrc\n";
const SANDBOX_ARGS = JSON.stringify({ command: "ls" });

function sandboxItem(shape, id, done) {
  if (shape.startsWith("ext")) {
    return {
      id,
      type: "sandcrab:tool_call",
      status: done ? "completed" : "in_progress",
      call_id: `sc_${id}`,
      name: "bash",
      arguments: SANDBOX_ARGS,
      output: done ? SANDBOX_OUTPUT : null,
      error: null,
      exit_code: done ? 0 : null,
      duration_ms: done ? 12 : null,
    };
  }
  return {
    id,
    type: "mcp_call",
    status: done ? "completed" : "in_progress",
    server_label: "sandcrab",
    name: "bash",
    arguments: SANDBOX_ARGS,
    output: done ? SANDBOX_OUTPUT : null,
    error: null,
    approval_request_id: null,
    // Not in the SDK's McpCall: do extra fields survive parsing, toResponseInputItems and the runner?
    exit_code: done ? 0 : null,
    duration_ms: done ? 12 : null,
  };
}

function messageItem(id, text, done) {
  return {
    id,
    type: "message",
    role: "assistant",
    status: done ? "completed" : "in_progress",
    content: done ? [{ type: "output_text", text, annotations: [], logprobs: [] }] : [],
  };
}

function functionCallItem(id, done) {
  return {
    id,
    type: "function_call",
    status: done ? "completed" : "in_progress",
    call_id: `call_${id}`,
    name: "get_weather",
    arguments: done ? JSON.stringify({ city: "Lisbon" }) : "",
  };
}

function baseResponse(id, body, status) {
  return {
    id,
    object: "response",
    created_at: 1765230000,
    status,
    background: Boolean(body.background),
    error: null,
    incomplete_details: null,
    instructions: body.instructions ?? null,
    max_output_tokens: null,
    model: body.model ?? "sandcrab-agent",
    output: [],
    parallel_tool_calls: true,
    previous_response_id: body.previous_response_id ?? null,
    reasoning: { effort: null, summary: null },
    store: true,
    temperature: 1,
    text: { format: { type: "text" } },
    tool_choice: "auto",
    tools: body.tools ?? [],
    top_p: 1,
    truncation: "disabled",
    usage: null,
    metadata: {},
  };
}

function usage() {
  return {
    input_tokens: 10,
    input_tokens_details: { cached_tokens: 0 },
    output_tokens: 5,
    output_tokens_details: { reasoning_tokens: 0 },
    total_tokens: 15,
  };
}

function inputItems(body) {
  return Array.isArray(body.input) ? body.input : [];
}

// Builds the full event list of one turn; the JSON answer is the last snapshot.
function turn(shape, id, body) {
  const events = [];
  const seq = () => events.length;
  const push = (e) => events.push({ ...e, sequence_number: seq() });
  const output = [];

  push({ type: "response.created", response: baseResponse(id, body, "in_progress") });
  push({ type: "response.in_progress", response: baseResponse(id, body, "in_progress") });

  const callerFn = (body.tools ?? []).some((t) => t.type === "function" && t.name === "get_weather");
  const answered = inputItems(body).some((i) => i.type === "function_call_output");

  const emitMessage = (text) => {
    const index = output.length;
    const mid = `msg_${id}_${index}`;
    push({ type: "response.output_item.added", output_index: index, item: messageItem(mid, text, false) });
    const part = { type: "output_text", text: "", annotations: [], logprobs: [] };
    push({ type: "response.content_part.added", item_id: mid, output_index: index, content_index: 0, part });
    for (const delta of text.match(/.{1,8}/g)) {
      push({ type: "response.output_text.delta", item_id: mid, output_index: index, content_index: 0, delta, logprobs: [] });
    }
    push({ type: "response.output_text.done", item_id: mid, output_index: index, content_index: 0, text, logprobs: [] });
    push({
      type: "response.content_part.done",
      item_id: mid,
      output_index: index,
      content_index: 0,
      part: { ...part, text },
    });
    const item = messageItem(mid, text, true);
    push({ type: "response.output_item.done", output_index: index, item });
    output.push(item);
  };

  if (answered) {
    emitMessage("It is sunny in Lisbon.");
  } else {
    // The sandbox call: already run by the agent, reported for display only.
    const index = 0;
    const sid = `${shape.startsWith("ext") ? "sct" : "mcp"}_${id}`;
    push({ type: "response.output_item.added", output_index: index, item: sandboxItem(shape, sid, false) });
    if (shape === "ext" || shape === "mcpx") {
      push({ type: "sandcrab:tool_call.output.delta", item_id: sid, output_index: index, delta: SANDBOX_OUTPUT });
    }
    if (shape.startsWith("mcp")) {
      push({ type: "response.mcp_call.in_progress", item_id: sid, output_index: index });
      push({ type: "response.mcp_call_arguments.delta", item_id: sid, output_index: index, delta: SANDBOX_ARGS });
      push({ type: "response.mcp_call_arguments.done", item_id: sid, output_index: index, arguments: SANDBOX_ARGS });
      push({ type: "response.mcp_call.completed", item_id: sid, output_index: index });
    }
    const item = sandboxItem(shape, sid, true);
    push({ type: "response.output_item.done", output_index: index, item });
    output.push(item);

    if (callerFn) {
      const findex = output.length;
      const fid = `fc_${id}`;
      push({ type: "response.output_item.added", output_index: findex, item: functionCallItem(fid, false) });
      const args = JSON.stringify({ city: "Lisbon" });
      push({ type: "response.function_call_arguments.delta", item_id: fid, output_index: findex, delta: args });
      push({ type: "response.function_call_arguments.done", item_id: fid, output_index: findex, arguments: args });
      const fitem = functionCallItem(fid, true);
      push({ type: "response.output_item.done", output_index: findex, item: fitem });
      output.push(fitem);
    } else {
      emitMessage("Listed 2 files.");
    }
  }

  const final = { ...baseResponse(id, body, "completed"), output, usage: usage() };
  push({ type: "response.completed", response: final });
  return { final, events };
}

function send(res, code, obj) {
  res.writeHead(code, { "content-type": "application/json" });
  res.end(JSON.stringify(obj));
}

function sse(res, events) {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  for (const e of events) res.write(`event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`);
  res.end();
}

const server = http.createServer((req, res) => {
  let raw = "";
  req.on("data", (c) => (raw += c));
  req.on("end", () => {
    const url = new URL(req.url, "http://stub");
    if (url.pathname === "/_log") return send(res, 200, log);
    const m = url.pathname.match(/^\/(ext|extq|mcp|mcpx)\/v1\/responses(?:\/([^/]+))?(\/cancel)?$/);
    if (!m) return send(res, 404, { error: { message: `no route ${req.method} ${url.pathname}`, type: "not_found" } });
    const [, shape, id, cancel] = m;
    const body = raw ? JSON.parse(raw) : {};
    log.push({ method: req.method, path: url.pathname, query: url.search, body });

    if (req.method === "POST" && !id) {
      const rid = `resp_${shape}_${next++}`;
      const { final, events } = turn(shape, rid, body);
      if (body.background) {
        // Background: held as queued until a retrieve or a cancel; the turn's output is kept for cancel.
        const queued = { ...baseResponse(rid, body, "queued"), background: true };
        responses.set(rid, { response: queued, final, events, shape });
        return body.stream ? sse(res, [{ type: "response.queued", response: queued, sequence_number: 0 }]) : send(res, 200, queued);
      }
      responses.set(rid, { response: final, final, events, shape });
      return body.stream ? sse(res, events) : send(res, 200, final);
    }

    const entry = id && responses.get(id);
    if (!entry) return send(res, 404, { error: { message: `no response ${id}`, type: "invalid_request_error" } });

    if (req.method === "POST" && cancel) {
      // Cancel keeps what already ran: the sandbox call did happen, so it stays in the output.
      const ran = entry.final.output.filter((i) => i.type !== "message");
      entry.response = { ...entry.final, status: "cancelled", output: ran, usage: null };
      return send(res, 200, entry.response);
    }
    if (req.method === "GET") {
      if (url.searchParams.get("stream") === "true") {
        const after = Number(url.searchParams.get("starting_after") ?? -1);
        return sse(res, entry.events.filter((e) => e.sequence_number > after));
      }
      return send(res, 200, entry.response);
    }
    send(res, 405, { error: { message: "method not allowed", type: "invalid_request_error" } });
  });
});

server.listen(port, "127.0.0.1", () => console.log(`stub listening on 127.0.0.1:${port}`));
