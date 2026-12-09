# sandcrab-agent providers: the OpenAI Responses API and the ChatGPT sign-in

Research behind the `openai` and `codex` providers of `sandcrab-agent` (issue #7), and the design
that follows from it. User-facing reference: [`docs/sandcrab-agent.md`](../sandcrab-agent.md#model-providers).

**Status of every statement about the live service: not verified live.** Everything here was
read from public documentation and public source on 2026-12-03. No request was sent to
OpenAI with any credential, and no credential store on any machine was read. The code is
tested against synthetic fixtures only. What a live check must cover is listed
[at the end](#what-a-live-check-must-cover).

## Summary

1. The Responses API is a second OpenAI wire format next to Chat Completions. It fits the
   engine's Anthropic-shaped history well: typed input items, one item per function call,
   reasoning items that travel back encrypted. It is implemented in
   `crates/sandcrab-agent/src/llm/openai_responses/`.
2. `--provider openai` uses it with a static API key. This is the ordinary, documented use
   of the API.
3. **Reusing the Codex CLI's stored ChatGPT sign-in from another client is, on our reading
   of OpenAI's published terms, prohibited.** No sentence names the Codex token file, but
   the terms and the Sign in with ChatGPT documentation read together leave no room for it.
   `--provider codex` is therefore refused unless `--allow-codex-token-reuse` is given, and
   the flag's help text states the finding.
4. The route OpenAI does offer to other clients, Sign in with ChatGPT with the client's own
   registration against `https://api.openai.com/v1/responses`, is **permitted**. It needs a
   browser sign-in of our own, which was out of scope here. The Responses client built here
   is the one that route needs. This is the recommended follow-up.

## A. The Responses API wire format

Sources: OpenAI API guides for function calling, reasoning, prompt caching and streaming
(`https://platform.openai.com/docs/guides/...`), read 2026-12-03. The streaming event shapes
come from those guides and from the public Codex client source, which parses the same
stream; the full event reference page could not be read mechanically.

### Request

`POST {base}/responses`, `Authorization: Bearer <key>`, JSON body, `stream: true` for SSE.

| Field | Use |
| --- | --- |
| `model` | Model id |
| `instructions` | The system prompt |
| `input` | Array of typed items (below): the whole history when stateless |
| `tools` | Flat function tools: `{type: "function", name, description, parameters}` (no nested `function` object, unlike Chat Completions) |
| `tool_choice`, `parallel_tool_calls` | `"auto"`, `true` |
| `reasoning` | `{effort, summary}`. Documented effort values: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; which a model takes depends on the model. `summary: "auto"` asks for readable reasoning summaries |
| `store` | `false`: nothing is kept server-side, so there is no `previous_response_id` and the client sends the history each time |
| `include` | `["reasoning.encrypted_content"]`: reasoning items carry their content encrypted so a stateless client can send them back. The guide says that with `store: false` this is the default; the value is still accepted |
| `max_output_tokens` | Upper bound for one response, reasoning included |
| `prompt_cache_key` | Routing hint that keeps requests with one prefix on one cache |

Input items:

| Item | Shape |
| --- | --- |
| Message | `{type: "message", role: "user" \| "assistant" \| "developer" \| "system", content: [...]}` with parts `input_text`, `input_image` (`image_url`, also `data:` URLs) for input roles and `output_text` for the assistant |
| Function call | `{type: "function_call", call_id, name, arguments}`; `arguments` is a JSON string |
| Function result | `{type: "function_call_output", call_id, output}`; `output` is a string or an array of `input_text` / `input_image` parts |
| Reasoning | `{type: "reasoning", summary: [{type: "summary_text", text}], encrypted_content}` |

A reasoning item must be followed by the item it led to (a function call or a message); the
guide asks for reasoning items to be passed back between function calls of one turn.

### Stream

Server-sent events, each `data:` a JSON object with a `type`:

| Event | Meaning |
| --- | --- |
| `response.created` | The response object: `id`, `model` |
| `response.output_item.added` | A new output item at `output_index`: `reasoning`, `message` or `function_call` (with `call_id`, `name`) |
| `response.output_text.delta` | Text of a message item |
| `response.refusal.delta` | Refusal text of a message item |
| `response.reasoning_summary_part.added`, `response.reasoning_summary_text.delta` | Reasoning summary text, in parts |
| `response.function_call_arguments.delta` / `.done` | The argument string of one call, in pieces, then whole |
| `response.output_item.done` | The finished item, complete (for reasoning: with `encrypted_content`) |
| `response.completed` | The final response with `output` and `usage` |
| `response.incomplete` | Cut short: `incomplete_details.reason` is `max_output_tokens` or `content_filter` |
| `response.failed`, `error` | A failure inside the stream, with `code` and `message` |

Usage: `input_tokens` (cached tokens included), `input_tokens_details.cached_tokens`,
`output_tokens` (reasoning included), `output_tokens_details.reasoning_tokens`.

Unlike Chat Completions there is no `finish_reason`: the stop reason follows from the
terminal event and from whether the output holds function calls. And unlike Chat
Completions each function call is closed by its own event, so a call is complete before the
response is.

### How it maps to the engine

The table is in [`docs/sandcrab-agent.md`](../sandcrab-agent.md#what-the-responses-path-translates).
Design decisions:

- **Stateless** (`store: false`), like the other clients: the journal is the only memory,
  and a resumed session sends the same bytes.
- **Reasoning items are stored opaque.** The finished item is kept under `responses_item`
  in the `thinking` block that shows its summary, and sent back as it came, minus `id` and
  `status` (ids are only meaningful with server-side storage). Items without
  `encrypted_content` are not sent back. A reasoning item that ends an assistant turn with
  nothing after it is dropped, since the API rejects a dangling one.
- **Echo is on by default** (`--echo-reasoning=false` turns it off): the guide recommends
  it for function calling, and with it off the model reasons again from nothing each step.
- **Effort is passed through unchanged.** The value set is the model's business; a rejected
  value is answered with an error that names the field.
- The retry loop is the shared one (`llm/retry.rs`), lifted out of the Anthropic client and
  used by all three clients.

## B. How the Codex CLI signs in and calls the model

Source: the public repository `openai/codex`, branch `main`, read 2026-12-03 (login, auth
storage and model client sources). Nothing below was observed on a machine or on the wire.

### Storage

- `codex login` stores credentials in `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`)
  or in the OS keyring, by `cli_auth_credentials_store = file | keyring | auto | ephemeral`.
- The file is one JSON document: `auth_mode`, `OPENAI_API_KEY` (API-key mode), `tokens`
  (`id_token`, `access_token`, `refresh_token`, `account_id`, optionally
  `oauth_provenance {issuer, client_id}`), `last_refresh`.
- OpenAI's documentation says to treat the file like a password
  (`https://developers.openai.com/codex/auth`).

### Refresh

- When: before a request if the access token's JWT `exp` is within 5 minutes, otherwise if
  `last_refresh` is older than 8 days; and once after a 401.
- How: JSON `POST https://auth.openai.com/oauth/token` (or the stored issuer's
  `/oauth/token`) with `grant_type: "refresh_token"`, `client_id` (the Codex CLI's public
  client id, or the stored provenance client id), `refresh_token`, and a `refresh_reason`.
  The answer may carry a new `id_token`, `access_token` and `refresh_token`; refresh tokens
  rotate.
- Permanent failures (sign in again): HTTP 401, the codes `refresh_token_expired`,
  `refresh_token_reused`, `refresh_token_invalidated`, or 400 `invalid_grant`.
- Persisting: under an exclusive lock on `auth.lock` in the same directory, the file is read
  again, and written only if its tokens are still the ones that were refreshed: pretty JSON
  to a private temporary file (mode 0600) in the same directory, then a rename. A file that
  another process already refreshed is left alone and its tokens are used.

### The model call

- With a ChatGPT sign-in the client calls `POST https://chatgpt.com/backend-api/codex/responses`,
  a Responses-shaped endpoint, with `Authorization: Bearer <access token>`, the header
  `chatgpt-account-id`, an `originator` header naming the client, and session headers.
- The body is a stateless Responses request: `store: false`, `stream: true`,
  `include: ["reasoning.encrypted_content"]`, `prompt_cache_key`. On current `main` the base
  instructions travel as the first `developer` message rather than in `instructions`, and
  neither `max_output_tokens` nor `temperature` is sent.

### What `--provider codex` does with this

`llm/codex_auth.rs` is a `TokenSource` that reads the file store only (not the keyring),
never signs in by itself, and otherwise follows the above: the file is read again for every
request, refused when it is readable by group or others, refreshed on expiry and once after
a 401, and written back the way described under "Persisting". A file it cannot replace
safely (a hard link, a read-only file) is not written: the new tokens then live in memory
for the process and a warning says so. Tokens are held in the redacting `Secret` type and
are absent from `Debug` output, errors, events and the session journal; tests assert this.

It identifies itself as `sandcrab-agent` (`originator`, `User-Agent`), not as Codex.

## C. What OpenAI's terms say about reusing that sign-in

Read 2026-12-03. Quotes are verbatim. This is an engineering reading, not legal advice.

### The sentences

**Terms of Use** (`https://openai.com/policies/terms-of-use/`, effective 2026-01-01):

- "You may not share your account credentials or make your account available to anyone
  else"
- You may not "Automatically or programmatically extract data or Output"
- You may not "Interfere with or disrupt our Services, including circumvent any rate limits
  or restrictions or bypass any protective measures or safety mitigations we put on our
  Services"

**Sign in with ChatGPT Terms** (`https://openai.com/policies/sign-in-with-chatgpt-terms/`,
effective 2026-11-04), which bind an application that uses a ChatGPT sign-in:

- "Use your app's own name during sign-in and activation. Do not impersonate OpenAI, another
  application or entity, or another open-source project."
- "Obtain and use SIWC access and refresh tokens ("Authentication Tokens") only through
  OpenAI's supported sign-in flow and as authorized by the user."
- "Any persistent storage of Authentication Tokens must be local and under the user's
  control"
- "Connected application only. Use the user's plan only for the application they connected."
- On enforcement: "we may suspend or disable your application's access"

**Sign in with ChatGPT documentation for open-source applications**
(`https://developers.openai.com/siwc/token-sharing-open-source` and its pages
`/models-and-inference`, `/sign-in`, `/preview-limitations`):

- An open-source application registers its own client per user
  (`client_id=dynamic_agent_client`, its own name as `agent_name_hint`) and then calls
  `POST https://api.openai.com/v1/responses` with the OAuth access token.
- "Use the public Responses API endpoint above for this ChatGPT plan usage flow; do not
  point it at ChatGPT's `backend-api` endpoints."

**Codex authentication documentation** (`https://developers.openai.com/codex/auth`):

- "The ChatGPT desktop app, Codex CLI, and IDE extension support both sign-in methods"
- "For general OpenAI API calls, continue to use Platform API keys."

**Help center**
(`https://help.openai.com/en/articles/20001542-using-your-chatgpt-plan-in-other-apps-and-sites`):
a ChatGPT plan can be used in participating applications that the user connects, each with
its own limits.

One statement points the other way. In the public discussion `openai/codex#8338` a
maintainer wrote about third-party clients using the sign-in: "I'm an engineer, not a
lawyer... our terms of use and code license are quite permissive, and OSS projects like
OpenCode are doing things similar". It is an informal remark by an engineer who says he is
not speaking to the terms, and it is not a licence. The Sign in with ChatGPT Terms quoted
above are the specific and later-dated text.

### Verdict

| Use | Verdict | Why |
| --- | --- | --- |
| `--provider openai`: Responses API with a Platform API key | **Permitted** | The documented use of the API |
| Sign in with ChatGPT with our own registration, calling `api.openai.com/v1/responses` | **Permitted** | The route the terms and docs describe for other applications; subject to the SIWC Terms |
| `--provider codex`: another client reading the Codex CLI's stored tokens and calling `chatgpt.com/backend-api/codex` | **Prohibited** on our reading; not named word for word | See below |

No sentence says "do not read `auth.json`". Three published statements, each on its own,
exclude what `--provider codex` does:

1. The tokens were issued to the Codex CLI's client for the Codex CLI. A second client that
   uses them did not obtain them "only through OpenAI's supported sign-in flow", and the
   plan is used by an application other than "the application they connected".
2. It refreshes them with the Codex CLI's client id, which is presenting as another
   application to the token endpoint, whatever the `originator` header says.
3. It calls the endpoint the documentation says not to point a plan-usage client at.

The Terms of Use clause on circumventing restrictions covers the same ground more
generally: the supported flow carries per-application limits, and this route goes around
them.

### Risk to the account holder

The risk is carried by the person whose ChatGPT account it is, not by the tool: rate limits,
suspension or loss of the ChatGPT account, at OpenAI's discretion and without notice being
promised. A secondary risk is technical: two clients refreshing one rotating refresh token
can invalidate each other (`refresh_token_reused`), which signs the Codex CLI out. The
locked re-read before writing narrows this window; it does not close it against a client
that holds tokens in memory.

### Consequence in the code

- `--provider codex` without `--allow-codex-token-reuse` is an error that states the finding
  and names `--provider openai` as the alternative.
- The opt-in is a flag only. There is no environment variable for it, so it cannot be left
  on by a forgotten `.env` line.
- `codex` is never inferred from the environment, and neither is `openai`.
- The session start line names the provider and the file the sign-in comes from.

### Recommended follow-up

Implement Sign in with ChatGPT for open-source applications as its own token source:
dynamic registration under the name `sandcrab-agent`, a loopback callback with PKCE, tokens in a
file of our own under the state directory, refresh against
`https://auth.openai.com/api/accounts/oauth/token`, inference on
`https://api.openai.com/v1/responses`. The documentation lists request fields that route
does not take (`max_output_tokens`, `temperature`, `metadata`, `truncation`, `user`,
`previous_response_id`; no `system` role messages; tools grouped in namespaces), so the
preset will need its own request options, as `codex` has. Once it exists, `--provider codex`
can be removed.

## What a live check must cover

Nothing below has been done. `crates/sandcrab-agent/scripts/responses-probe.sh` sends the
client's request shapes with a key or token from the environment and writes sanitized
output.

With an API key (`--provider openai`):

1. The streamed event names and shapes: a function call, two parallel calls, a reasoning
   item with `encrypted_content`, summary deltas.
2. The follow-up request: reasoning item without `id`, `function_call`,
   `function_call_output` accepted; a text answer comes back.
3. Usage fields, cached tokens on a repeated prefix, the effect of `prompt_cache_key`.
4. Which `reasoning.effort` values and whether `reasoning.summary: "auto"` are accepted by
   the models in use, and the error body when not.
5. Error bodies: wrong key, unknown model, rate limit, exhausted quota, `response.failed`
   and `response.incomplete` in the stream.
6. Image input, in a user message and in a `function_call_output`.
7. One real `sandcrab-agent` run end to end, and a resume.

With a ChatGPT sign-in (`--provider codex`, only by an account holder who accepts the risk
above):

8. That the endpoint accepts the request at all from a client that is not Codex, with
   `originator: sandcrab-agent`, and which headers and body fields it requires or rejects.
9. Refresh on expiry and after a 401 against the real token endpoint, and that the Codex
   CLI still works afterwards with the file this client wrote.
10. The 401 body of an expired token and the body of a plan-limit answer.
