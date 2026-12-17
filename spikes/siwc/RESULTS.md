# SIWC spike results

Issue [#142](https://github.com/polvera-org/sandcrab/issues/142). Run by the account holder with
[`probe.py`](probe.py) (see [`README.md`](README.md)).

**Status: not run yet.** Every "Live answer" below is blank until the run. "Docs say" was read on
2026-12-16 from the pages listed under [Sources](#sources); the design doc has the full reading
([`docs/design/agent-providers.md`](../../docs/design/agent-providers.md), "Re-read 2026-12-16").

Run record (fill in): date, host placeholder, ChatGPT plan, model used, output file name.

| Date | Host | Plan | Model | Output file |
| --- | --- | --- | --- | --- |
| not run yet | | | | |

## Questions of the flow step

| # | Question | Docs say | Live answer |
| --- | --- | --- | --- |
| 1 | Registration endpoint and body | None. The authorize request is the registration: `GET https://auth.openai.com/api/accounts/authorize?client_id=dynamic_agent_client&agent_name_hint=crab&ext_agent_host_id=urn:uuid:<uuid>&...`; the issued `client_id` (`oaiapp_...`) comes back in the callback. | not run yet |
| 2 | Is registration as `crab` accepted, or refused or reviewed? | Not stated. The "request a client ID" review page covers the website and plugin routes, not this one. | not run yet |
| 3 | Authorize endpoint | `https://auth.openai.com/api/accounts/authorize` | not run yet |
| 4 | Token endpoint | `https://auth.openai.com/api/accounts/oauth/token` (form-encoded; also refresh) | not run yet |
| 5 | Scopes | Requested `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`; the callback lists the granted ones. Without `chatgpt.tokens.use.direct` plan usage is off. | not run yet |
| 6 | Redirect URI rules | `http://127.0.0.1:<port>/auth/callback`; host `127.0.0.1` (not `localhost`), path exact, only the port may vary on later sign-ins. Does an ephemeral port work on the first sign-in? | not run yet |
| 7 | Device-code flow (headless, ACP, serve) | Not documented. Remote VMs: sign in locally, copy the credential file. | not run yet (discovery document: `device_flow_advertised`) |
| 8 | Token lifetimes | Access token 3600 s (`expires_in`), refresh token 30 days, replaced on each refresh | not run yet |
| 9 | Refresh: rotation, old refresh token, `earliest_refresh_at` | Replacement refresh token each time; old token behaviour and the meaning of `earliest_refresh_at` not stated | not run yet |
| 10 | Does the old access token survive a refresh? | Not stated | not run yet |
| 11 | ID token claims and signature | Verify against OpenAI's JWKS; check iss, aud = issued client id, exp, nonce; use `sub` as identity. The probe does not check the signature. | not run yet |
| 12 | Models a Plus or Pro plan exposes | `GET https://api.openai.com/v1/models`, entries with `visibility == "list"`; examples use `gpt-6.1-sol`, `gpt-6.2-sol` | not run yet |
| 13 | One streamed call: events, usage fields, headers | `store: false`, `stream: true`, success only after `response.completed` | not run yet |
| 14 | Follow-up with `function_call_output` accepted? Reasoning items without `id`? | Not stated | not run yet |
| 15 | Is `originator: crab` or a `User-Agent` required, rejected, or ignored? | Codex app-server sets the originator to its client name, "should match `agent_name_hint`"; no header requirement documented | not run yet |

## Refused fields

Docs say (page `/preview-limitations`): these are unsupported; `previous_response_id` must be
omitted over HTTP; `system`-role items are rejected; tools may be grouped in namespaces; `store: false`
and `stream: true` are required. The probe sends each field alone on top of a minimal request and
records the status and error body.

| Field | Docs say | Live status | Error code / param | Error message (sanitized) |
| --- | --- | --- | --- | --- |
| `max_output_tokens` | unsupported | not run yet | | |
| `temperature` | unsupported | not run yet | | |
| `metadata` | unsupported | not run yet | | |
| `truncation` | unsupported | not run yet | | |
| `user` | unsupported | not run yet | | |
| `previous_response_id` | omit over HTTP | not run yet | | |
| `system` role message | rejected | not run yet | | |
| `background` | unsupported | not run yet | | |
| `conversation` | unsupported | not run yet | | |
| `max_tool_calls` | unsupported | not run yet | | |
| `prompt_cache_retention` | unsupported | not run yet | | |
| `safety_identifier` | unsupported | not run yet | | |
| `top_logprobs` | unsupported | not run yet | | |
| `top_p` | unsupported | not run yet | | |
| `moderation`, `multi_agent`, `prompt` | unsupported (not probed: shape unknown) | not run yet | | |
| `developer` role message | not stated | not run yet | | |
| `instructions` | not stated (the replacement for a system message) | not run yet | | |
| `tool_choice`, `parallel_tool_calls` | not stated | not run yet | | |
| `reasoning.effort`, `reasoning.summary` | not stated | not run yet | | |
| `include: ["reasoning.encrypted_content"]` | not stated | not run yet | | |
| `prompt_cache_key` | not stated | not run yet | | |
| `store: true` | refused (must be `false`) | not run yet | | |
| `stream: false` | refused (must be `true`) | not run yet | | |
| all crab client fields together | | not run yet | | |
| tool namespaces | supported | not run yet (not probed: the item shape is not in the docs) | | |

## Error bodies

| Case | Docs say | Live |
| --- | --- | --- |
| Invalid access token | 401, body may be `{"detail": "..."}` | not run yet |
| Usage limit exceeded | 429, `subscription_sharing_usage_limit_exceeded`; after the stream starts, `response.failed` | not run yet (not provoked by the probe) |
| Unsupported capability | 400, `subscription_sharing_unsupported_capability`, `error.param` names the field | not run yet |
| Plan usage not enabled / `access_denied` at authorize | stop; do not exchange | not run yet |
| Refresh refused | `invalid_grant`, `refresh_token_reused`, `refresh_token_expired`, ... | not run yet |

## Verdict

Not run yet. Fill in one of: registration works and the route is usable as documented (go, with the
list of differences); registration works with restrictions (what changed in the plan); registration
refused (stop the track, report; `opencode-go` and the rename still ship).

## Decisions this feeds

- `siwc-token` (flow): endpoints, scopes, the redirect port rule, whether refresh may be early.
- `siwc-provider` (flow): the request options of the `chatgpt` preset (fields to drop, `instructions`
  instead of a system message), error mapping, models from the list endpoint.
- Whether `crab serve` may offer the `chatgpt` provider (terms section 3.1, "general-purpose API access
  for other tools"); the probe cannot answer that, the owner or OpenAI can.
- Headless and ACP: sign in on a machine with a browser, copy the credential file (no device flow
  unless question 7 says otherwise).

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
- Discovery document: `https://auth.openai.com/.well-known/openid-configuration` (not fetched yet; the probe does)
