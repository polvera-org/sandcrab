# Spike: do the official OpenAI SDKs accept our Responses items?

2026-12-08. Issue [#22](https://github.com/polvera-org/sandcrab/issues/22), gates `sandcrab-agent serve`
([#31](https://github.com/polvera-org/sandcrab/issues/31)). Throwaway: a canned stub server and two SDK scripts.
No real API was called, no key was used, nothing was spent.

**Decision: report a sandbox tool call as an `mcp_call` item with `server_label: "sandcrab"`, streamed with
core events and the SDK-known `response.mcp_call*` events only. Never send a `sandcrab:*` event on the
default stream.** Reasons and conditions are in [Decision](#decision).

## Why this matters

The agent runs its sandbox tools itself. If `serve` reported those calls as `function_call`, an SDK caller
would take them as "run this and send me the output". The call must be shown, not handed over. Two shapes
were on the table:

- an extension item `sandcrab:tool_call`, as Open Responses asks for types outside its spec
  ("MUST be prefixed with the implementor slug");
- the SDK-known `mcp_call`, which the OpenAI SDKs already model as "a tool the server ran".

## What ran

| File | What |
| --- | --- |
| `stub.mjs` | Node HTTP stub: `POST /v1/responses` (JSON, SSE, `background`), `GET /v1/responses/{id}` (JSON, SSE replay with `starting_after`), `POST …/cancel`, `GET /_log` (request bodies, so a script can check what an SDK sent back). The path prefix picks the variant below. |
| `py/check.py` | Python SDK: every operation, one JSON line each |
| `py/probe_class.py` | What a Python caller gets for the extension item (class, fields) |
| `ts/check.mjs` | TypeScript SDK: the same operations, plus `toResponseInputItems()` and `ResponsesToolRunner` |
| `ts/types-check.ts` | Compile-time: what TypeScript lets a caller write for each shape (`npm run types`) |
| `run.sh`, `table.mjs` | Start the stub, run both SDKs over all variants, print the table below |

Variants (stub path prefix):

| Prefix | Sandbox item | Stream events for it |
| --- | --- | --- |
| `ext` | `{"type": "sandcrab:tool_call", call_id, name, arguments, output, error, exit_code, duration_ms}` | `output_item.added/done` + extension event `sandcrab:tool_call.output.delta` |
| `extq` | same | `output_item.added/done` only |
| `mcp` | `{"type": "mcp_call", server_label: "sandcrab", name, arguments, output, error, approval_request_id, exit_code, duration_ms}` | `output_item.added/done`, `response.mcp_call.in_progress`, `response.mcp_call_arguments.delta/done`, `response.mcp_call.completed` |
| `mcpx` | same as `mcp` | as `mcp`, plus one `sandcrab:tool_call.output.delta` (to tell the event from the item) |

`exit_code` and `duration_ms` sit on the `mcp_call` too, to see whether fields the SDK does not know survive.

Versions, pinned:

| SDK | Version | Pin |
| --- | --- | --- |
| Python `openai` | 3.66.0 (pydantic 2.14.4, httpx2 2.18.1, CPython 3.11.2) | `py/requirements.txt` |
| TypeScript `openai` | 7.71.0 (Node 26.14.0, TypeScript 7.0.2 for the type check) | `ts/package.json`, `ts/package-lock.json` |

Run:

```sh
uv venv /some/venv && uv pip install --python /some/venv/bin/python -r py/requirements.txt
(cd ts && npm ci)
PYTHON=/some/venv/bin/python ./run.sh 8787
```

Every check reads back every field of the sandbox item (`type`, `name`, `arguments`, `output`, `exit_code`,
and `server_label` for `mcp_call`). **works**: the call succeeds and all fields are readable; **loses data**:
the call succeeds but a field is gone or changed; **breaks**: the SDK throws.

## Results

| SDK | Operation | `sandcrab:tool_call` + `sandcrab:` event | `sandcrab:tool_call`, core events only | `mcp_call`, `response.mcp_call.*` events | `mcp_call` + one `sandcrab:` event |
| --- | --- | --- | --- | --- | --- |
| python openai 3.66.0 | create | works¹ | works¹ | works | works |
| python openai 3.66.0 | stream (raw events) | works¹ | works¹ | works | works |
| python openai 3.66.0 | stream helper | works¹ ² | works¹ ² | works | works |
| python openai 3.66.0 | retrieve | works¹ | works¹ | works | works |
| python openai 3.66.0 | retrieve + stream resume | works¹ ² | works¹ ² | works | works |
| python openai 3.66.0 | cancel (background) | works¹ | works¹ | works | works |
| python openai 3.66.0 | function call: `previous_response_id` | works | works | works | works |
| python openai 3.66.0 | function call: explicit history | works | works | works | works |
| typescript openai 7.71.0 | create | works³ | works³ | works | works |
| typescript openai 7.71.0 | stream (raw events) | works | works | works | works |
| typescript openai 7.71.0 | stream helper | **breaks** | works | works | **breaks** |
| typescript openai 7.71.0 | retrieve | works | works | works | works |
| typescript openai 7.71.0 | retrieve + stream resume | **breaks** | works | works | **breaks** |
| typescript openai 7.71.0 | cancel (background) | works | works | works | works |
| typescript openai 7.71.0 | function call: `previous_response_id` | works | works | works | works |
| typescript openai 7.71.0 | function call: explicit history, raw `response.output` | works | works | works | works |
| typescript openai 7.71.0 | function call: explicit history, `toResponseInputItems()` (the README way) | **breaks** | **breaks** | works | works |
| typescript openai 7.71.0 | function call: `ResponsesToolRunner`, no `mcp` tool declared | **breaks** | **breaks** | **breaks** | **breaks** |
| typescript openai 7.71.0 | function call: `ResponsesToolRunner` + `{type: "mcp", server_label: "sandcrab", server_url, require_approval: "never"}` | n/a | n/a | works | works |
| typescript openai 7.71.0 | function call: `ResponsesToolRunner` + `{type: "mcp", server_label: "sandcrab"}` | n/a | n/a | **breaks** | **breaks** |
| typescript openai 7.71.0 | function call: `ResponsesToolRunner` + `{type: "mcp", server_label: "sandcrab", require_approval: "never"}` | n/a | n/a | works | works |

No row lost data: wherever a call succeeded, every field came through, including `exit_code` and
`duration_ms` on `mcp_call`. The SDKs sent the item back unchanged when the caller replayed it as history.

1. Python parses `sandcrab:tool_call` as **`ResponseOutputMessage`** (the first member of its item union),
   with `role = None`, `content = None` and our fields as pydantic extras. Reading `item.output` works;
   `isinstance(item, ResponseOutputMessage)` is `True`, so caller code that dispatches on the class
   takes it for a message and fails on `item.content[0]` (`py/probe_class.py`).
2. The stream helper prints a pydantic `PydanticSerializationUnexpectedValue` warning for the mistyped item.
3. TypeScript keeps the item as plain JSON, but its `ResponseOutputItem` union is closed:
   `item.type === 'sandcrab:tool_call'` does not compile (TS2367 "no overlap", `ts/types-check.ts`). The
   caller has to cast `response.output` away from the SDK types. `mcp_call` narrows to `McpCall`.

The failures, verbatim:

- TS stream helper and stream resume, any `sandcrab:*` **event** (`ext`, `mcpx`):
  `OpenAIError: Unhandled response stream event: unknown`. The helper's accumulator accepts a closed list of
  event types (`internal/responses/response-accumulator.mjs`). `mcpx` shows that the event alone causes it:
  the same `mcp_call` with core events only works. The extension **item** with core events only (`extq`)
  passes the helper.
- TS `toResponseInputItems()`, extension item: `TypeError: Unsupported response item type: sandcrab:tool_call`.
  The README tells callers who keep their own history to use this helper.
- TS `ResponsesToolRunner`, extension item: `ResponsesToolRunnerError: Unsupported response output item.`
  No declaration can make the runner accept it.
- TS `ResponsesToolRunner`, `mcp_call` with no `mcp` tool declared:
  `Server output requires its declared tool and MCP server label.`; with a label-only declaration:
  `MCP call requires a matching approval request.` With `require_approval: "never"` it works, and
  `server_url` is not needed.

Python has no `toResponseInputItems()` and no tool runner, so it has nothing that checks item types.

## Decision

**`mcp_call`, `server_label: "sandcrab"`.** Reasons:

- It is the only shape that works in every operation of both SDKs, including the TypeScript paths callers
  are told to use for function calling (`toResponseInputItems()`, `ResponsesToolRunner`). The extension item
  breaks both, and no request setting fixes that.
- It is typed in both SDKs (`McpCall`): Python gets the right class, TypeScript narrows on `type`.
- Its meaning fits: a tool the server already ran, with `output` and `error`, never handed to the caller.
  SDK callers already skip it when they look for work to do.
- Fields of our own (`exit_code`, `duration_ms`) ride along: they survived parsing, retrieve, cancel,
  history replay, `toResponseInputItems()` and the runner in both SDKs.

What it costs, said plainly:

- **Open Responses.** Its spec (2026-04-24) has no `mcp_call`, and it says item types outside the spec MUST
  carry an implementor slug. `mcp_call` breaks that rule; `sandcrab:tool_call` follows it. We pick SDK
  compatibility over the letter of the extension rule: #31's first promise is "anyone can use the agent from
  an OpenAI SDK". The compliance suite itself does not decide between the two shapes. Its `ItemField` is a
  closed `oneOf` (message, function call and output, reasoning, compaction), so a response with either sandbox
  item fails its schema check. #31's compliance runs therefore have to use a fake model turn that makes no
  sandbox call.
- **Borrowed meaning.** `mcp_call` says "MCP server". `server_label: "sandcrab"` names the owner. `serve` never
  connects to a caller's MCP server.

Rules for `serve` (#31) that follow from the results:

1. Sandbox calls go out as `mcp_call` with `server_label: "sandcrab"` and `status` `completed` or `failed`.
   While a call is running, `output` and `error` are `null` and `status` is `in_progress`. `exit_code` and
   `duration_ms` may be added.
2. Stream them with `response.output_item.added/done`, `response.mcp_call.in_progress`,
   `response.mcp_call_arguments.delta/done` and `response.mcp_call.completed/failed` (`failed` is in both SDKs'
   event types but this spike did not send it). **Never put a `sandcrab:*`
   event on the default stream**: it breaks the TypeScript stream helper and resume, whatever the item shape.
   If live tool output is ever wanted, it needs an opt-in request field.
3. Accept those `mcp_call` items back as **input** (callers who keep their own history send them back,
   unchanged, extra fields included) and treat them as already run, never run them again.
4. Accept exactly one `mcp` tool entry, `{type: "mcp", server_label: "sandcrab", require_approval: "never"}`
   (with or without `server_url`), as "this caller knows about the sandbox tools". `ResponsesToolRunner` needs it.
   Answer any other `mcp` tool with 400, as #31 does for unsupported fields.
5. The runner sends `include: ["reasoning.encrypted_content"]` on every request. `serve` must accept that value
   (ignore it, or return reasoning items), or the TypeScript runner gets a 400.
6. Caller function tools stay `function_call` items, as before. `previous_response_id` and explicit history both
   worked with either shape.

## Limits

- One version of each SDK, taken on 2026-12-08. These SDKs move fast: re-run `run.sh` on upgrade. In #31,
  the scripts become CI checks against the real server.
- The stub sends canned, well-formed events. It does not test ordering faults or slow streams.
- Not covered: the WebSocket transport (out of the v0.4.0 scope), `responses.parse()`, structured output, and
  the Agents SDKs.
