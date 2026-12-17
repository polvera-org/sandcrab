# SIWC spike results

Issue [#142](https://github.com/polvera-org/sandcrab/issues/142). Run by the account holder with
[`probe.py`](probe.py) (see [`README.md`](README.md)). Docs facts were read on 2026-12-16 (sources at the
end); the design doc has the reading ([`docs/design/agent-providers.md`](../../docs/design/agent-providers.md),
"Re-read 2026-12-16").

**Status: run live twice on 2026-12-17 on a ChatGPT Plus plan. Verdict: registration as `crab` is accepted
and the route works as documented, with the differences below.** The first run
(`out/probe-20261217T004552Z.json`) misparsed the stream because the server sends it without a
`Content-Type` header; it is kept only as evidence of that. All answers come from the second run
(`out/probe-20261217T004942Z.json`). `out/` is git-ignored; the output is sanitized, and a cut of it is in
[`crates/sandcrab-agent/tests/fixtures/siwc/`](../../crates/sandcrab-agent/tests/fixtures/siwc/).

| Date | Host | Plan | Model | Output file |
| --- | --- | --- | --- | --- |
| 2026-12-17 | owner's Mac, system browser | ChatGPT Plus | `gpt-6.3-astra` (later runs default to a luna model) | `out/probe-20261217T004942Z.json` |

Not run (still open): the 429 usage-limit body, the 403/503 pre-stream bodies, `refresh_token_reused` and the
other refresh error bodies, a second sign-in with the saved `client_id` and `id_token_hint`, a Pro plan,
the reuse of an old refresh token after rotation, tool namespaces, `moderation`, `multi_agent`, `prompt`, ID token
signature verification, a reasoning item round trip, and any image or file input.

## Questions of the flow step

| # | Question | Docs say | Live answer |
| --- | --- | --- | --- |
| 1 | Registration endpoint and body | None. The authorize request is the registration: `GET https://auth.openai.com/api/accounts/authorize?client_id=dynamic_agent_client&agent_name_hint=crab&ext_agent_host_id=urn:uuid:<uuid>&...`; the issued `client_id` comes back in the callback. | Confirmed. The callback carried `code`, `state`, `client_id` (an `oaiapp_` id), `scope` and `iss`. No separate call exists. |
| 2 | Is registration as `crab` accepted? | Not stated | **Accepted**, no review step. About 9 s from opening the URL to the callback, by hand. |
| 3 | Authorize endpoint | `https://auth.openai.com/api/accounts/authorize` | Matches the discovery document's `authorization_endpoint`. |
| 4 | Token endpoint | `https://auth.openai.com/api/accounts/oauth/token` | Matches `token_endpoint`. Revocation endpoint is also in the discovery document. |
| 5 | Scopes | Requested `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct` | All six granted, in the callback `scope` and the token response. The discovery document's `scopes_supported` lists only the first four, so do not use it to check the others. |
| 6 | Redirect URI rules | `http://127.0.0.1:<port>/auth/callback`, only the port may vary | An **ephemeral port worked on the first sign-in**. |
| 7 | Device-code flow | Not documented | **Not advertised**: `grant_types_supported` is `authorization_code`, `refresh_token`; no `device_authorization_endpoint`. Headless use means sign in on a machine with a browser and copy the credential file. |
| 8 | Token lifetimes | Access 3600 s, refresh 30 days | Access token 3600 s (`expires_in` and `exp - iat`). The refresh token's 30 days were not measured. |
| 9 | Refresh: rotation, `earliest_refresh_at` | Replacement refresh token each time | Refresh succeeded **immediately** after sign-in (about 0.65 s). The refresh token **rotated**, the access token changed, a new `id_token` came back. `earliest_refresh_at` is present on both responses (unix seconds, about 54 minutes after issue, 6 minutes before the access token expires), so it reads as a hint for when to refresh, not a gate: the immediate refresh was not refused. Whether the old refresh token still works was not tested. |
| 10 | Does the old access token survive a refresh? | Not stated | **Yes**: `GET /v1/models` with the pre-refresh token returned 200. |
| 11 | ID token claims and signature | Verify against JWKS, check iss, aud, exp, nonce | Claims: `at_hash aud auth_time email email_verified exp iat iss jti name nonce sid sub` and `https://api.openai.com/auth`. iss, aud = issued client id and nonce matched. The probe does not check the signature (`jwks_uri` is in the discovery document). |
| 12 | Models on Plus | `GET /v1/models`, `visibility == "list"` | 13 entries, 9 listed: `gpt-6.3-astra`, `gpt-6.2-astra`, `gpt-6.2-sol`, `gpt-6.1-terra`, `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`, `gpt-5.6-luna`. Top-level key is `models`; each entry has about 65 keys (`slug`, `display_name`, `visibility`, `context_window`, `supported_reasoning_levels`, `available_in_plans`, `base_instructions`, ...). |
| 13 | One streamed call | `store: false`, `stream: true`, success only after `response.completed` | 200. See [Stream shape](#stream-shape). The function call came back as expected. |
| 14 | Follow-up with `function_call_output` accepted? | Not stated | **Accepted** (200, `response.completed`), `function_call` sent without its `id`. The answer text was empty: see [Open](#open). |
| 15 | `originator: crab` / `User-Agent` | No requirement documented | The probe sent `originator: crab` and a custom `User-Agent`; both calls were accepted. Not tested without them, so whether they are required is unknown. |

## Refused fields

Docs say (page `/preview-limitations`): these are unsupported, `previous_response_id` must be omitted over
HTTP, `system`-role items are rejected. Each field was sent alone on a minimal request.

| Field | Docs say | Live | Message |
| --- | --- | --- | --- |
| `max_output_tokens` | unsupported | **accepted (200)**, contrary to the docs | none. Whether the limit is enforced was not checked. |
| `temperature` | unsupported | refused, 400 | `Unsupported parameter: temperature` |
| `metadata` | unsupported | refused, 400 | `Unsupported parameter: metadata` |
| `truncation` | unsupported | refused, 400 | `Unsupported parameter: truncation` |
| `user` | unsupported | refused, 400 | `Unsupported parameter: user` |
| `previous_response_id` | omit over HTTP | refused, 400 | `Unsupported parameter: previous_response_id` |
| `background` | unsupported | refused, 400 | `Unsupported parameter: background` |
| `conversation` | unsupported | refused, 400 | `Unsupported parameter: conversation` |
| `max_tool_calls` | unsupported | refused, 400 | `Unsupported parameter: max_tool_calls` |
| `prompt_cache_retention` | unsupported | refused, 400 | `Unsupported parameter: prompt_cache_retention` (the server echoes `"24h"` in the response object anyway) |
| `safety_identifier` | unsupported | refused, 400 | `Unsupported parameter: safety_identifier` |
| `top_logprobs` | unsupported | refused, 400 | `Unsupported parameter: top_logprobs` |
| `top_p` | unsupported | refused, 400 | `Unsupported parameter: top_p` |
| `system` role message | rejected | refused, 400 | `System messages are not allowed` |
| `moderation`, `multi_agent`, `prompt` | unsupported | not run (shape unknown) | |
| `developer` role message | not stated | **accepted** | |
| `instructions` | not stated | **accepted** | |
| `tool_choice`, `parallel_tool_calls` | not stated | **accepted** | |
| `reasoning.effort`, `reasoning.summary` | not stated | **accepted** (the models emitted no reasoning items or tokens on these prompts) | |
| `include: ["reasoning.encrypted_content"]` | not stated | **accepted** | |
| `prompt_cache_key` | not stated | **accepted** | |
| `store: true` | must be `false` | refused, 400 | `Store must be set to false` |
| `stream: false` | must be `true` | refused, 400 | `Stream must be set to true` |
| all crab client fields together | | **accepted**; the function call came back | |
| tool namespaces | supported | not run | |

So the crab preset drops: `temperature`, `metadata`, `truncation`, `user`, `previous_response_id`,
`background`, `conversation`, `max_tool_calls`, `prompt_cache_retention`, `safety_identifier`, `top_logprobs`,
`top_p`; moves the system prompt to `instructions`; always sends `store: false` and `stream: true`. It may keep
`max_output_tokens`, `instructions`, `tool_choice`, `parallel_tool_calls`, `reasoning`, `include`, `prompt_cache_key`,
but because `max_output_tokens` contradicts the docs, treat it as unstable and tolerate a later refusal.

## Error bodies

| Case | Live |
| --- | --- |
| Refused request field, bad `store`/`stream`, `system` role | HTTP 400, `Content-Type: application/json`, body **`{"detail": "<message>"}`**. No `error` object, no `code`, no `param`: the field name is only in the message text. |
| Invalid access token | HTTP 401, the standard shape `{"error": {"code": "invalid_api_key", "message": "Incorrect API key provided: ...", "param": null, "type": "invalid_request_error"}}`, and a `www-authenticate: Bearer realm="OpenAI API"` header. The message points at platform API keys, not at sign-in. |
| 429 usage limit, 403 and 503 pre-stream, `access_denied` at authorize, refresh errors | not run |

Fixtures: `error-400-*.json`, `error-401-invalid-token.json`.

## Stream shape

A client has to tolerate these (fixtures `stream-function-call.sse`, `stream-follow-up.sse`):

- **No `Content-Type` header** on the 200 stream (only `x-` headers were recorded). Detect SSE from the body
  (`event:` / `data:` lines), or because the request had `stream: true`, not from `text/event-stream`.
- Event names seen: `response.created`, `response.in_progress`, `response.output_item.added`,
  `response.function_call_arguments.delta` and `.done`, `response.content_part.added`, `response.output_text.delta` and
  `.done`, `response.content_part.done`, `response.output_item.done`, **`response.metadata`** (new to us),
  `response.completed`. Every event data object carries `sequence_number` and `safety_buffering`.
- Message items carry **`phase`** (`final_answer`). Function call items have `status`.
- `usage` has extra parts: `input_tokens_details.cache_write_tokens` and `cache_write_tokens_details`
  (`ttl_30m_tokens`, `ttl_12h_tokens`), and an **`attribution`** object (per item and `request_fields.tools`
  token counts). `reasoning_tokens` was 0 throughout.
- The response object has many fields beyond the public API's, e.g. `access_programs`, `input_transformations`,
  `image`, `tool_usage`.
- The response object echoes defaults the client did not send: `prompt_cache_retention: "24h"`,
  `reasoning.effort: "medium"`, `temperature: 1.0`.
- Response headers `x-codex-safety-buffering-enabled`, `x-codex-safety-buffering-faster-model` (`gpt-6-luna`),
  `x-codex-turn-state`, `x-models-etag`, `x-oai-request-id`; the stream response carried no rate-limit headers.
- A `Content-Type` is present on JSON responses (token endpoint, 400, 401).

## Other results

- Revocation: POST to `revocation_endpoint` returned 200 with an empty body.
- Response times: token exchange 0.9 s, models 1.7 s, streamed calls 1.8 to 2.8 s on a tiny prompt.
- The refresh and the old-token check passed in the same run, so the access token stays valid at least until
  it expires.

## Open

1. **Empty follow-up text.** After `function_call_output` the answer was a `message` item (`phase: final_answer`)
   with `output_text.text == ""`, 4 output tokens, and **no `response.output_text.delta` event** (a plain prompt does
   emit deltas). Check whether the text arrives in another event, whether the probe's request caused it (the
   `function_call` was sent without `id`; the model may have answered nothing), or whether this is the route's
   behavior. Needs a raw-stream capture of that one call before `siwc-provider` relies on it.
2. Whether `max_output_tokens` is enforced or silently ignored.
3. Whether `originator` / `User-Agent` matter.
4. Reasoning items: none were produced, so the reasoning round trip (`encrypted_content`, no `id`) is untested.
5. Usage-limit behavior on Plus (429 and `response.failed`), and what the Plus five-hour window did over about 30 calls.
6. Pro plan, and whether a Plus registration differs from a Pro one.
7. Second sign-in with the saved `client_id` and `id_token_hint`.
8. Old refresh token after rotation.
9. Terms 3.1 and `serve` (see below).

## Decisions this feeds

- `siwc-token` (flow): endpoints, scopes, ephemeral redirect port is fine, refresh can run right after sign-in,
  refresh rotates the token (serialize and write atomically), ID token verification needs a JWKS-capable
  dependency or an explicit decision to skip signature checks.
- `siwc-provider` (flow): the drop list above, `instructions` instead of a system message, `{"detail": ...}` as a
  second error shape next to `{"error": {...}}`, SSE detection without a content type, tolerance for `response.metadata`,
  `phase` and the extra usage fields, models from the list endpoint with `visibility == "list"`.
- Whether `crab serve` may offer the `chatgpt` provider (terms 3.1, "general-purpose API access for other
  tools"): the probe cannot answer that; the owner or OpenAI can.
- Headless and ACP: sign in interactively, copy the credential file.

## Sources

Read 2026-12-16. All under `https://developers.openai.com/siwc/` unless noted.

- Overview: `token-sharing-open-source`
- Registration and sign-in: `token-sharing-open-source/sign-in`
- Accounts and sessions (refresh, revocation, Plus usage limit): `token-sharing-open-source/profiles-and-sessions`
- Models and inference: `token-sharing-open-source/models-and-inference`
- Token reference: `token-sharing-open-source/token-reference`
- Errors and recovery: `token-sharing-open-source/errors-and-recovery`
- Self-hosted VMs: `token-sharing-open-source/self-hosted-vms`
- Codex app-server: `token-sharing-open-source/codex-app-server`
- Preview limitations: `token-sharing-open-source/preview-limitations`
- Request a client ID (website and plugin routes): `request-client-id`
- Terms: `https://openai.com/policies/sign-in-with-chatgpt-terms/` (effective 2026-11-04)
- Discovery document: `https://auth.openai.com/.well-known/openid-configuration` (fetched by the probe)
