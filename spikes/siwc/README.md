# Spike: Sign in with ChatGPT for open-source applications (SIWC)

Issue [#142](https://github.com/polvera-org/sandcrab/issues/142), flow step `siwc-spike` in
[`docs/plans/crab-providers.flow.yaml`](../../docs/plans/crab-providers.flow.yaml). Design background:
[`docs/design/agent-providers.md`](../../docs/design/agent-providers.md) section C, including
"Re-read 2026-12-16".

This is the gate for the whole SIWC track. It answers, against the real service, whether our
registration as `crab` works, what the endpoints accept and refuse, and whether a device-code flow
exists. If registration is refused, the track stops and the OpenCode Go and rename tracks still ship.

## What it does

`probe.py` is Python 3 standard library only. Run it with `python3 -I`.

1. Fetches the OpenID discovery document (no credentials) and records endpoints, grant types, and
   whether a device-code endpoint is advertised.
2. Signs in: opens the authorize URL (also printed) with `client_id=dynamic_agent_client`,
   `agent_name_hint=crab`, a fresh `ext_agent_host_id` (`urn:uuid:...`), PKCE S256, `state`, `nonce`,
   `resource`. A listener on `127.0.0.1` accepts exactly one callback with the matching state and
   gives up after 5 minutes. The issued `client_id` arrives in the callback. There is no separate
   registration request.
3. Exchanges the code at the token endpoint. Checks scopes, and the ID token claims (issuer,
   audience, nonce) without verifying the signature, which needs a crypto library.
4. `GET /v1/models`, one streamed `POST /v1/responses` with one function tool, one follow-up with
   `function_call_output`.
5. One refresh. Then checks that the old access token still works, and records whether the refresh
   token rotated.
6. A matrix of one request per field: every field the docs list as refused, a `system` role item,
   then the fields the crab client sends (`instructions`, `tool_choice`, `reasoning`, `include`,
   `prompt_cache_key`, ...), then all of those together. Each records status and error body.
7. One request with a made-up access token, to record the 401 body.
8. With `--revoke`: revokes the refresh token at the discovery document's `revocation_endpoint`.

About 30 `/v1/responses` calls, each with a tiny prompt. Tokens live in memory only.
Output goes to `spikes/siwc/out/probe-<UTC time>.json`, sanitized: every token, JWT, code, host id,
issued client id, email, account or org id and any long opaque string is replaced, and the file is
refused (not written) if a known secret or a token-shaped string is still in it. `out/` is git-ignored;
read the file, then paste it back (or `git add -f` it).

## Risk

- It uses **the account holder's ChatGPT plan**. The requests are tiny, but on Plus the five-hour
  limit is shared with every other app on the plan.
- SIWC for open-source apps is a **preview**. Nothing here has been run against the service yet.
  OpenAI may refuse the registration of `crab`, change a field, or close the feature.
- It registers a client for `crab` and leaves a connected app in ChatGPT Settings. `--revoke`
  revokes the refresh token; disconnect `crab` in ChatGPT Settings afterwards either way.
- Use an account you are fine using for this. Do not run it from CI, and do not run it on a
  shared machine: the browser step signs in as whoever is logged in there.
- The terms ([Sign in with ChatGPT Terms](https://openai.com/policies/sign-in-with-chatgpt-terms/))
  allow the app's own use of the user's plan only. This spike is that: one user, one app, local.

## Run it

Check first, no network and no credentials:

```
python3 -I spikes/siwc/probe.py --self-test
python3 -I spikes/siwc/probe.py --dry-run
```

The live run, on a machine with a browser, from the repository root:

```
python3 -I spikes/siwc/probe.py --revoke
```

Options:

| Flag | Meaning |
| --- | --- |
| `--model SLUG` | Model to use. Default: the first `luna` model `GET /v1/models` lists (cheapest), else the first entry. |
| `--revoke` | Revoke the refresh token at the end. |
| `--port N` | Fixed loopback port. Default: ephemeral. The docs' example is `1455`; try it if the authorize page rejects the redirect URI. |
| `--no-browser` | Only print the URL. |
| `--skip-probes` | Skip the field matrix (sign-in, call, follow-up, refresh only). |
| `--save DIR` | Write the tokens, mode 0600, to `DIR/siwc-spike-tokens.json`. `DIR` must be outside any git checkout. Not with `--revoke`. |
| `--load FILE` | Reuse a `--save` file instead of signing in. For a second run after an hour, or if the refresh was refused as too early. |
| `--wait-refresh S` | If the refresh is refused before `earliest_refresh_at`, wait up to `S` seconds and retry once. |

The refresh may be refused straight after sign-in (the token response carries `earliest_refresh_at`).
If it is, the output says so. Then run once more with `--save /some/scratch/dir`, wait, and run
`--load /some/scratch/dir/siwc-spike-tokens.json --skip-probes --revoke`.

If the browser lands on an error page instead of the callback, copy the final URL from the address bar
into the report (it holds the OAuth error, never a token), and try `--port 1455`.

## What to paste back

1. The `out/probe-*.json` file, after a read-through.
2. The last screen of terminal output (the field matrix).
3. Whatever the browser showed if sign-in failed (screenshot or text, with the account name hidden).
4. The names of the models that appeared in the picker or the list, and the ChatGPT plan (Plus, Pro,
   other). The plan name is not in the output file.

Then fill [`RESULTS.md`](RESULTS.md). The fixtures for `crates/sandcrab-agent/tests/fixtures/siwc/`
are cut from the output file later; the `siwc-spike` flow step has the grep that must print nothing
for them.
