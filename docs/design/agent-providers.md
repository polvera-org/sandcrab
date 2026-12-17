# sandcrab-agent providers: the OpenAI Responses API and the ChatGPT sign-in

Research behind the `openai` and `codex` providers of `sandcrab-agent` (issue #7), and the design
that follows from it. **`codex` is removed** (issue #142): provider `chatgpt`, crab's own Sign in
with ChatGPT, replaces it ([D. Provider `chatgpt` as built](#d-provider-chatgpt-as-built)). The
parts about `codex` below are kept as the record of why. User-facing reference: [`docs/crab.md`](../crab.md#model-providers).

**Status of every statement about the live service: not verified live.** Everything here was
read from public documentation and public source on 2026-12-03. No request was sent to
OpenAI with any credential, and no credential store on any machine was read. The code is
tested against synthetic fixtures only. What a live check must cover is listed
[at the end](#what-a-live-check-must-cover).

Exception: the Sign in with ChatGPT route was checked live on 2026-12-17, see
[Live check 2026-12-17](#live-check-2026-12-17).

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
   `--provider codex` was therefore refused unless `--allow-codex-token-reuse` was given
   (historical: both are removed, see item 4).
4. The route OpenAI does offer to other clients, Sign in with ChatGPT with the client's own
   registration against `https://api.openai.com/v1/responses`, is **permitted**. It is
   implemented as provider `chatgpt` (issue #142, [section D](#d-provider-chatgpt-as-built)),
   on the Responses client built here, and `--provider codex` is gone.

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

The table is in [`docs/crab.md`](../crab.md#what-the-responses-path-translates).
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

### What `--provider codex` did with this (historical, removed in #142)

`llm/codex_auth.rs` was a `TokenSource` that reads the file store only (not the keyring),
never signs in by itself, and otherwise follows the above: the file is read again for every
request, refused when it is readable by group or others, refreshed on expiry and once after
a 401, and written back the way described under "Persisting". A file it cannot replace
safely (a hard link, a read-only file) is not written: the new tokens then live in memory
for the process and a warning says so. Tokens are held in the redacting `Secret` type and
are absent from `Debug` output, errors, events and the session journal; tests assert this.

It identifies itself as `sandcrab-agent` (`originator`, `User-Agent`), not as Codex.

## C. What OpenAI's terms say about reusing that sign-in

Read 2026-12-03, re-read 2026-12-16 (see [Re-read 2026-12-16](#re-read-2026-12-16): the page
paths, the registration step, the refused-field list and the headless story changed or were
wrong). Quotes are verbatim. This is an engineering reading, not legal advice.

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
(`https://developers.openai.com/siwc/token-sharing-open-source`; its pages live under that path:
`/sign-in`, `/profiles-and-sessions`, `/models-and-inference`, `/token-reference`,
`/errors-and-recovery`, `/self-hosted-vms`, `/preview-limitations`. The shorter paths
`/siwc/sign-in` etc. that this section first cited return 404):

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

### Consequence in the code (historical, removed in #142)

- `--provider codex` without `--allow-codex-token-reuse` is an error that states the finding
  and names `--provider openai` as the alternative.
- The opt-in is a flag only. There is no environment variable for it, so it cannot be left
  on by a forgotten `.env` line.
- `codex` is never inferred from the environment, and neither is `openai`.
- The session start line names the provider and the file the sign-in comes from.

### Recommended follow-up (implemented in #142: [section D](#d-provider-chatgpt-as-built))

Implement Sign in with ChatGPT for open-source applications as its own token source:
registration under the name `crab` (the agent was renamed from `sandcrab-agent`; the name hint
and the `originator` should match and stay stable), a loopback callback with PKCE, tokens in a
file of our own under the state directory, refresh against
`https://auth.openai.com/api/accounts/oauth/token`, inference on
`https://api.openai.com/v1/responses`. The documentation lists request fields that route
does not take (full list in [Re-read 2026-12-16](#re-read-2026-12-16); no `system` role
messages, so the system prompt goes in `instructions`), so the preset will need its own
request options, as `codex` has. Once it exists, `--provider codex` can be removed.

The live check for this route is `spikes/siwc/` (issue #142), run by the account holder.

### Re-read 2026-12-16

All seven pages of `https://developers.openai.com/siwc/token-sharing-open-source/` and the
Sign in with ChatGPT Terms (effective 2026-11-04) were read again. Still not verified live.
What differs from the text above or from what the plan assumed:

1. **Page paths.** The pages sit under `/siwc/token-sharing-open-source/`, not directly under
   `/siwc/`. The URLs cited on 2026-12-03 for `/sign-in`, `/models-and-inference` and
   `/preview-limitations` now 404.
2. **There is no registration endpoint to call.** "Dynamic registration" is the authorize
   request itself: `GET https://auth.openai.com/api/accounts/authorize` with
   `client_id=dynamic_agent_client`, `agent_name_hint=crab` and `ext_agent_host_id`. The
   issued `client_id` (`oaiapp_...`) comes back in the loopback callback next to `code` and
   `state`, and is the one to save and to use at the token endpoint. The plan's "registration
   body" does not exist.
3. **Authorize parameters:** `response_type=code`, `redirect_uri=http://127.0.0.1:<port>/auth/callback`
   (host must be `127.0.0.1`, not `localhost`; scheme, host and path must match exactly, only the
   port may vary on later sign-ins; start the listener first), `scope=openid profile email
   offline_access resource.invoke chatgpt.tokens.use.direct`, `resource=https://api.openai.com/v1`,
   `state`, `nonce`, `code_challenge_method=S256`, `code_challenge`. `ext_agent_host_id` is
   required: `urn:ietf:params:oauth:jwk-thumbprint:...` (recommended), `urn:uuid:<uuidv4>` or
   `did:key:...`, generated once per host and persisted before the first sign-in; not a credential.
   Reauthorization uses the saved `client_id`, omits `agent_name_hint`, and may send the retained
   `id_token` as `id_token_hint`. No client secret.
4. **Token endpoint** `POST https://auth.openai.com/api/accounts/oauth/token`, form-encoded:
   `authorization_code` with `client_id`, `code`, `code_verifier`, `redirect_uri`, `resource`.
   Response: `access_token`, `refresh_token`, `id_token`, `token_type`, `expires_in` (3600),
   `scope`, `earliest_refresh_at`. Refresh: `grant_type=refresh_token`, saved `client_id` (not
   `dynamic_agent_client`), `refresh_token`, `resource`; omit `scope`. Access token 1 hour, refresh
   token 30 days, replaced on every refresh ("serialize refreshes per session"). The docs do not say
   whether the previous refresh token keeps working, nor what `earliest_refresh_at` forbids.
   Refresh errors: `invalid_grant`, `invalid_refresh_token`, `token_expired`,
   `refresh_token_expired`, `refresh_token_invalidated`, `refresh_token_reused` (repeat OAuth),
   `invalid_client` (fix configuration). The ID token must be checked (JWKS signature, issuer,
   audience = issued client id, expiry, nonce) and `chatgpt.tokens.use.direct` must be among the
   granted scopes. Revocation: the `revocation_endpoint` of
   `https://auth.openai.com/.well-known/openid-configuration`.
5. **No device-code flow is documented.** For a remote VM the docs say to sign in locally and
   copy the credential file (client id, tokens, id token) over a secure channel; the VM keeps its
   own host id (`/self-hosted-vms`; "host-specific usage attribution and revocation ... for
   transferred sessions are not yet available"). So `serve` and ACP can only use a sign-in made
   interactively, on a machine with a browser, and then copied.
6. **Refused fields** (`/preview-limitations`) are more than the six in the plan: `background`,
   `conversation`, `max_output_tokens`, `max_tool_calls`, `metadata`, `moderation`, `multi_agent`,
   `prompt`, `prompt_cache_retention`, `safety_identifier`, `temperature`, `top_logprobs`,
   `top_p`, `truncation`, `user`. `previous_response_id` must be omitted over HTTP. Explicit
   `{type: "message", role: "system"}` input items are rejected; `input` must be an array. `store:
   false` and `stream: true` are required on every request.
7. **Tools: correction.** Function tools and custom tools are supported, and they may be grouped in
   namespaces or supplied as `additional_tools` input items; the follow-up as first written
   listed namespaces among what the route does not take, which the docs do not say. Not supported:
   image generation, file search, code interpreter, native computer use, hosted MCP and
   connectors, Responses `tool_search` (client-side execution does not change that),
   `programmatic_tool_calling` in top-level `tools`. Web search depends on model and workspace
   policy. Inputs: text, images, files where the model takes them; no audio or video, no Files
   upload API.
8. **Models.** `GET https://api.openai.com/v1/models` with the same bearer returns `{"models":
   [...]}`; keep entries with `visibility == "list"`, show `display_name`, send `slug` as `model`.
   Account-specific, so refresh the list on an account switch. The docs' examples use
   `gpt-6.1-sol` and `gpt-6.2-sol`. Documented headers: only `Authorization: Bearer`; the Codex
   app-server example sets the `originator` to its `clientInfo.name`, which "should match the
   `agent_name_hint`". Disable client retries and use a 2 minute timeout, as the SDK examples do.
9. **Errors.** Before the stream: 401 (identity or direct permission not accepted), 403 (policy,
   for example region), 503 (direct routing unavailable), bodies like `{"detail": "..."}`. In the
   Responses error body: `subscription_sharing_user_not_eligible` (403),
   `subscription_sharing_usage_limit_exceeded` (429; do not guess a reset time),
   `subscription_sharing_usage_unavailable` (503), `subscription_sharing_unsupported_capability`
   (400, `error.param` names the field), `subscription_sharing_route_not_supported` (403),
   `subscription_sharing_invalid_user` (401), `chatpass_v2_scope_not_authorized` (403),
   `chatpass_v2_invalid_authorization_context` (403), `subscription_sharing_user_unavailable`
   (503). After the stream started, the limit errors arrive as `response.failed`. A stream without
   `response.completed` is an error. If `access_denied` or the scope is missing, plan usage is
   not enabled for the account. OpenAI does not notify the app when the user disconnects it.
10. **Limits.** For ChatGPT Plus, the five-hour usage limit "is shared across all apps using their
    plan, including private and open-source clients"; it does not apply to Pro (`/profiles-and-sessions`).
    The pages name no eligible plans, regions, rate limits or registration limits, and say nothing
    about approval for registering `dynamic_agent_client`. The separate "Request a client ID" page
    (a review, "a select group of commercial partners") is for the website and plugin routes, not
    this one.
11. **Terms, §3.1, newly relevant:** "Do not provide general-purpose API access for other tools or
    unrelated requests"; "Users must be able to use their ChatGPT plan through SIWC without paying
    you"; no pooling, transferring, reselling or sharing of plan usage or tokens; "Use the user's
    plan only for the application they connected". The first and the last bear on
    `sandcrab-agent serve`, which exposes a Responses API and model listing to other programs:
    serving a ChatGPT-plan session from it is not obviously "the application they connected".
    The `chatgpt` provider should not be offered by `serve` until that is read as allowed, or the
    spike answer below says how OpenAI treats it. Storage must be local and under the user's
    control (so the `0600` file is right, and copying it to a VM is the documented path).


### Live check 2026-12-17

Run by the account holder on a ChatGPT Plus plan with `spikes/siwc/probe.py`, model `gpt-6.3-astra`
(results: `spikes/siwc/RESULTS.md`, fixtures: `crates/sandcrab-agent/tests/fixtures/siwc/`). It
confirms the route and corrects the documentation in these places:

1. **Registration as `crab` is accepted**, with no review step. The callback carries `code`, `state`,
   `client_id`, `scope` and `iss`. An ephemeral loopback port worked on the first sign-in, and the
   six requested scopes were all granted. The discovery document's `scopes_supported` lists only
   four of them and advertises no device-code grant, which agrees with item 5.
2. **`max_output_tokens` is accepted** (HTTP 200), although the preview-limitations page lists it as
   unsupported. Whether the limit is enforced was not checked. Every other documented field was refused
   with 400 (`temperature`, `metadata`, `truncation`, `user`, `previous_response_id`, `background`,
   `conversation`, `max_tool_calls`, `prompt_cache_retention`, `safety_identifier`, `top_logprobs`,
   `top_p`), as were a `system` role item, `store: true` and `stream: false`. Accepted: `instructions`,
   a `developer` role item, `tool_choice`, `parallel_tool_calls`, `reasoning.effort`, `reasoning.summary`,
   `include: ["reasoning.encrypted_content"]`, `prompt_cache_key`, and all of those together.
3. **The 400 body is `{"detail": "<message>"}`**, not the `{"error": {code, param, ...}}` shape that the
   errors page describes for the `subscription_sharing_*` codes. The field name appears only in the message
   text (`Unsupported parameter: temperature`, `System messages are not allowed`, `Store must be set to
   false`). A 401 for an invalid token does use the standard `{"error": {"code": "invalid_api_key"}}` body
   and its message talks about platform API keys. A client has to read both shapes. The 403, 429 and 503
   bodies were not provoked.
4. **The 200 stream has no `Content-Type` header.** A client that waits for `text/event-stream` finds no
   events (the first live run failed this way). Detect SSE from the request (`stream: true`) or from the
   body.
5. **The stream has parts the public API's does not:** a `response.metadata` event, `sequence_number` and
   `safety_buffering` on every event, `phase` on message items, `cache_write_tokens` and an `attribution`
   object in `usage`, and many extra response fields. Response headers include `x-codex-turn-state`,
   `x-codex-safety-buffering-*` and `x-models-etag`. Event parsing must ignore what it does not know.
6. **Tokens.** Access token 3600 s. Refresh right after sign-in succeeded, rotated the refresh token and
   returned a new `id_token`; the previous access token stayed valid. `earliest_refresh_at` (about 54 minutes
   after issue) behaves as a hint, not a gate. Revocation returned 200 with an empty body. The ID token's
   issuer, audience and nonce matched; its signature was not checked by the probe.
7. **Plus plan models** (`GET /v1/models`, `visibility == "list"`): `gpt-6.3-astra`, `gpt-6.2-astra`,
   `gpt-6.2-sol`, `gpt-6.1-terra`, `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`, `gpt-5.6-luna`.
8. **Open:** after a `function_call_output` the model's answer arrived as an empty `output_text` with no
   `output_text.delta` event (4 output tokens); the cause is not known. No reasoning items were produced, so
   the reasoning round trip is untested. Usage-limit behavior on Plus, a Pro plan, a second sign-in with
   `id_token_hint`, and the reuse of an old refresh token were not run.

### Live run of crab 2026-12-17

The built client, not the probe: `crab` on macOS Apple Silicon with the libkrun backend, by the account
holder on a ChatGPT Plus plan, model `gpt-6-luna`. Every step worked:

1. `crab login chatgpt` opened the browser, took the answer on the loopback listener and printed the
   signed-in line with the account's email.
2. A one-shot task that called `file_write` and then `file_read` in the sandbox, through to a text answer.
3. `crab --continue` resumed that session and ran another turn.
4. `crab logout chatgpt` revoked the token and deleted the sign-in file.

Not specifically checked by this run: refresh after the access token expired, a plan usage limit, reasoning items
echoed on a later request, ACP with a saved sign-in, and a Pro plan.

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

With a ChatGPT sign-in (`--provider codex`, historical: the provider is removed). For the permitted route (Sign in with ChatGPT), the equivalents of items 8 to 10 are
recorded by `spikes/siwc/`, not by this list:

8. That the endpoint accepts the request at all from a client that is not Codex, with
   `originator: sandcrab-agent`, and which headers and body fields it requires or rejects.
9. Refresh on expiry and after a 401 against the real token endpoint, and that the Codex
   CLI still works afterwards with the file this client wrote.
10. The 401 body of an expired token and the body of a plan-limit answer.

## D. Provider `chatgpt` as built

Issue #142. Tested against a fake issuer and a fake Responses server on loopback, with the fixtures of
the live check, then run live (see [Live run of crab 2026-12-17](#live-run-of-crab-2026-12-17)).

**Sign-in** (`crates/sandcrab-agent/src/llm/siwc.rs`; `crab login chatgpt`, `/login chatgpt`, and the
interactive start when `chatgpt` is chosen without a sign-in):

- Every sign-in is a dynamic registration: `client_id=dynamic_agent_client`, `agent_name_hint=crab`,
  `ext_agent_host_id=urn:uuid:<v4>` (generated once, kept in `<state root>/agent/chatgpt-host-id`, kept
  across sign-outs), the six scopes, `resource=https://api.openai.com/v1`, PKCE S256, `state`, `nonce`.
  Reauthorization with the saved `client_id` is not used: it is not verified live.
- The listener binds `127.0.0.1:0` before the browser opens (`open` / `xdg-open`; the address is always
  printed, `--no-browser` prints only). It answers 404 to other paths and 400 to a wrong `state`
  (compared in constant time) and keeps waiting; the first callback with the right `state` closes it,
  so a second callback is refused at the socket. Nothing arrives within 5 minutes: the sign-in fails.
  The callback must carry `iss` equal to the issuer (RFC 9207), `code` and the issued `client_id`.
- The code exchange and every refresh are form-encoded POSTs to
  `https://auth.openai.com/api/accounts/oauth/token` with the issued `client_id` and `resource`. The
  answer must hold a refresh token and the `chatgpt.tokens.use.direct` scope. The ID token's `iss`,
  `aud`, `nonce` and `exp` are checked; its signature is not (it comes straight from the token endpoint
  over TLS, OIDC Core 3.1.3.7).
- Tokens live in `<state root>/agent/chatgpt.json`, mode 0600 in a 0700 directory, written by a temporary
  file and a rename under a lock (`chatgpt.lock`, `File::lock`) shared with other crab processes. A file
  readable by group or others is refused with the `chmod 600` to run.
- Refresh when the access token is within 5 minutes of expiry, and once after a 401 (the request is then
  sent again once). Before refreshing, the file is read again under the lock: tokens another process
  refreshed meanwhile are used as they are, so the rotating refresh token is spent once. A refused
  refresh says to run `crab login chatgpt`; a server failure is retried like any request.
- `crab logout chatgpt` / `/logout chatgpt` revokes the refresh token at the discovery document's
  `revocation_endpoint` (only on the issuer's origin) and deletes the file; it is deleted even when the
  revocation fails, and the message says so.
- No token appears in `Debug`, errors, logs, events or the session journal (`Secret`, hand-written
  `Debug`, error bodies never quoted); the tests assert it.

**Requests** (`openai_responses` with `plan_restricted`): base `https://api.openai.com/v1` only (another
`--base-url` is refused: the tokens are issued for this API), `stream: true` and `store: false` always,
none of the twelve refused fields, the system prompt in `instructions` and no `system` role item (one
would be sent as `developer`), `prompt_cache_key` per session, `originator: crab`. Answers: an event
stream without `Content-Type`, `response.metadata`, `phase`, `attribution` and `cache_write_tokens` are
read; a `{"detail"}` 400 names the refused parameter; a 401 says to sign in again; a plan usage limit
(`subscription_sharing_*`, `usage_limit_reached`, `usage_not_included`) is not retried and gives the
reset time when the answer has one. Models: `GET /v1/models`, entries with `visibility == "list"`, by
`slug`; there is no default model, and a terminal start asks for one.

**Front ends.** The start line says `provider chatgpt: ... ChatGPT plan, sign-in in <file>` (no account
name: that is printed only by `crab login chatgpt`).
`crab acp` uses a saved sign-in and otherwise says to run `crab login chatgpt` as the user the agent runs
as; with `--host-sandbox` it refuses `chatgpt`, since the tools would run as the process that can read
the sign-in file. `crab serve` refuses `chatgpt`, signed in or not (Terms 3.1, see the re-read above).
`chatgpt` is never inferred from the environment.

**Codex removed.** `--provider codex` (flag, variable or saved setting) is an error that names
`--provider chatgpt`; `--allow-codex-token-reuse`, `codex_auth.rs` and the `originator: sandcrab-agent`
header are gone. A stored session that ran on `codex` resumes on `chatgpt` with one notice, without its
stored reasoning items (they were encrypted for the other endpoint). The first such resume records the move
in the journal (a `step` record with `provider`), so later resumes are `chatgpt` sessions and keep the
reasoning of the turns run on `chatgpt`.
