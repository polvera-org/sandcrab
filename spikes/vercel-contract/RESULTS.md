# Spike: the provider contract (Vercel Sandbox REST API and port URLs)

2026-12-02 (evening, UTC 2026-12-03 01:50 to 02:40). Flow step `provider-contract` of
[`docs/plans/vercel-backend.flow.yaml`](../../docs/plans/vercel-backend.flow.yaml). It turns the "not verified"
lines of [design §12](../../docs/design/cloud-backend-vercel.md#12-provider-facts) into facts or named risks.
Throwaway scripts; the lasting output is the fixtures in
[`crates/sandcrab-backend-vercel/tests/fixtures/`](../../crates/sandcrab-backend-vercel/tests/fixtures/) and
the design.

Account: Hobby plan, region `iad1`. Three sandboxes were created, each 1 vCPU; none is left. Raw REST through
`curl` only (`vc.py` wraps it). The provider's SDK (`@vercel/sandbox` 5.1.0) was read, not run, to learn the
paths and bodies it sends.

## What ran

| Script | Sandbox | What |
| --- | --- | --- |
| `01-errors.sh`, `02-create.sh` | none | Error bodies and create validation: nothing is created by a `4xx` |
| `03-lifecycle.sh`, `04-policy.sh` | 1 (`/v2`, no image, `deny-all`) | Create, status, list, file write, commands, every network policy form, extend, stop, delete |
| `05-ws.sh`, `ws-probe.mjs`, `ws-idle.py`, `09-sudo.sh` | 2 (`/v3`, managed Ubuntu image, custom policy, 40 min) | The released `crabd` 0.1.0 (`x86_64-unknown-linux-gnu`, checked against `SHA256SUMS`) behind `bridge.cjs`; WebSocket idle, pings, message size, session end; how `sudo: true` works |
| `11-v3-default.sh` | 3 (`/v3`, no image) | Default image at `/v3`; delete while running |
| `06-image.sh`, `07-registry-auth.sh`, `08-registry-api.sh`, `find-slug.py` | none | Registry: stopped at `docker login` |
| `10-list.sh`, `12-ratelimit.sh` | none | Pagination; one attempt at a `429` |
| `13-cleanup.sh` | 2 | Delete after the timeout; count what is left in the project (0 of this spike, 0 running) |
| `show.py`, `logs.py`, `port-get.py` | | Print sanitized captures; plain GET on the port URL |
| `curate.py` | | Copies sanitized exchanges into the fixtures and refuses any that still holds a secret |

Run them with the three credentials in the environment and `VC_OUT` pointing outside the repository.
`out/raw/` holds real ids and URLs and must never be committed or printed.

## 1. REST shapes

All in the fixtures, one file per exchange. The points that differ from what the design assumed:

- **Create** answers on `/v1`, `/v2`, `/v3` and `/v4` with the same validation and the same body
  (`sandbox`, `session`, `routes`). Without `image`, `/v2` boots the legacy runtime (Amazon Linux 2023,
  user `vercel-sandbox`, cwd `/vercel/sandbox`, no `image` field in the answer) and `/v3` boots
  `vercel/sandbox/universal` (Ubuntu 26.04, user `ubuntu`, cwd `/vercel`). With `image` the answer carries
  `image` as `<repository>@sha256:<digest>`. The SDK creates at `/v3` and calls everything else at `/v2`.
- Create took 0.5 to 0.7 s. `timeout` is in milliseconds, at least 1000. `tags` is an object. Unknown fields
  are refused. `resources.vcpus` must be 1 or even. A name in use (even by a stopped sandbox) is refused.
- **Status**: `GET /v2/sandboxes/sessions/{id}` answers `session` and `routes`;
  `GET /v2/sandboxes/{name}?projectId=` answers `sandbox`, `session`, `routes`.
- **List**: `namePrefix` only with `sortBy=name`; `tags=key:value`; `cursor` is an opaque string.
- **File write**: `POST …/fs/write`, `Content-Type: application/gzip`, header `x-cwd`. The directory must
  exist (`…/fs/mkdir` with `{"path"}` makes it). Modes and symlinks are kept; a `..` entry or a body that is
  not gzip is `400` with `tar`'s stderr. A 64 MiB body was accepted in 10 s.
- **Command**: `POST …/cmd` with `command`, `args`, `cwd`, `env`, `sudo`, `wait`, `logs`. With `wait: true`
  the answer is `application/x-ndjson`: the command, then (only with `logs: true`) `{"stream","data"}`
  lines, then the command again with `exitCode`. Without `wait` it returns at once;
  `GET …/cmd/{id}?wait=true` and `GET …/cmd/{id}/logs` follow up. A binary that does not exist is
  `400 command_failed`.
- **Extend**: `POST …/extend-timeout {"duration": ms}` adds to the timeout.
- **Stop** needs `Content-Type: application/json` even without a body (`415` otherwise). It is synchronous
  (1.5 s) and can be repeated.
- **Delete**: `DELETE /v2/sandboxes/{name}?projectId=`; `404` the second time. Deleting a running sandbox
  is accepted.

## 2. Errors

| Case | Status | Body |
| --- | --- | --- |
| Invalid token | 403 | `{"error":{"code":"forbidden","message":"Not authorized","invalidToken":true}}` |
| No token | 403 | `…"missingToken":true` |
| Unknown session, sandbox name, command | 404 | `{"error":{"code":"not_found","message":…}}` |
| Invalid request | 400 | `code: bad_request`, the field in the message |
| `timeout` over the plan's 45 min | 400 | `bad_request`, message names the plan and the limit |
| `extend-timeout` past the limit | 400 | `sandbox_timeout_invalid` |
| Image that does not exist | 404 | `not_found`, "Image not found." |
| Command on a stopped session | 410 | `sandbox_stopped` |
| `sudo: true` without a `sudo` binary | 400 | `executable_not_found` |

A `401` does not exist on this API. A `429` was **not** recorded: 30 no-op deletes at once all answered
`404`, and nothing more was tried. Rate limit headers are on every authenticated answer:
`x-ratelimit-limit` (1000 for reads, commands and files; 20 for create; 20 for delete),
`x-ratelimit-remaining`, `x-ratelimit-reset` (epoch seconds). No `Retry-After` below `429`; the SDK reads it
on `429`, in seconds. `402` and `image_not_ready` were not reachable.

## 3. Custom image: not done

**Done later, 2026-12-03** (flow step `template-image`): with Docker logged in by `vercel vcr login docker`, a
push to `vcr.vercel.com/<team-slug>/<project>/<name>` worked and a sandbox booted from it by digest. The
answers are in [design R13](../../docs/design/cloud-backend-vercel.md#11-risks-and-the-step-that-retires-each).
What follows is the state of 2026-12-02.

- `docker login vcr.vercel.com --username <team id> --password-stdin` with the account token:
  `login attempt … failed with status: 404 Not Found`.
- `GET https://vcr.vercel.com/v2/`: `401` (Basic) without credentials, `403` with a wrong password, `404`
  `{"error":{"code":"not_found","message":"VCR Repository not found."}}` with the account token, as Basic
  or Bearer. The manifest of a public managed image is `404` with it too.
- The repository path wants the team slug: ids give `400 NAME_INVALID` "invalid team slug". The token may
  not read the team (`403 team_unauthorized`) nor list teams, and the project record names no host to
  derive it from.
- The documented routes are the provider's CLI (`vercel vcr login docker`, which mints a 12 h OIDC token)
  and, from CI, an OIDC token exchange with the team id as the user name. Neither was tried: the brief was
  to record this and stop.

So no custom image was pushed or booted, and these are open: the user a custom image's commands run as,
whether `USER` and `WORKDIR` are honoured, how long an image is `Preparing`, the `image_not_ready` body.
The image that was built for it (pinned `debian:trixie-slim` + `crabd` at `/opt/sandcrab/crabd`, 32.5 MB,
`linux/amd64`) was removed again.

What could be answered without it, on the managed Ubuntu image:

- Commands run as uid 1000 (`ubuntu`), pid 1 is `sandbox-init`.
- `sudo: true` is `sudo` from the image: process tree `sh (root)` ← `sudo (root)` ← `sandbox-init`.
  After `mv /usr/bin/sudo /usr/bin/sudo.off`, `sudo: true` answers `400 executable_not_found`
  ("executable file not found in $PATH: sudo"), and plain commands still work.

## 4. WebSocket on a port URL

One sandbox, 40 min timeout, session from 01:56:25 to its end. Client: `ws-probe.mjs`, a raw RFC 6455 client
on `mac-m2`; a second vantage point with `ws-idle.py` on `kvm-dedicated`.

| Probe | Result |
| --- | --- |
| `/echo`, nothing sent, from `mac-m2` | `ECONNRESET` after 183.2 s and 182.4 s |
| `/crabd` (auth + hello, then nothing), from `mac-m2` | `ECONNRESET` 182 s after the last frame |
| `/echo`, nothing sent, from `kvm-dedicated` | TCP FIN after 339.8 s and 339.9 s, no close frame |
| `/echo`, ping every 60 s; every 150 s | Open at 700 s, echo answered |
| `/crabd`, ping every 170 s | Open at 700 s, `crabd` `ping` answered |
| `/echo` and `/crabd`, ping every 15 s | Open for 2 343 s, until the session ended: 156 pings, 156 pongs each |
| Pings seen by the guest | All: the bridge counted them. The proxy sent no ping of its own |
| One message of 256 KiB, 1, 4, 8, 16, 32 MiB on `/echo` | All echoed intact, each as one frame (32 MiB: 55 s round trip through the Node bridge) |
| Session end (timeout reached at 02:36:25.6) | All four connections open at that moment (two with pings, one idle from each host) got a TCP FIN at 02:36:25.7, no close frame. Session: `status: stopped`, `stopReason: timeout`, `duration` 2 400 246 ms |
| Port URL afterwards | `GET /`: `502`, body `SANDBOX_NOT_LISTENING`, 35 s after the end; `410`, body `SANDBOX_STOPPED`, from 40 s after (also to a WebSocket upgrade) |

The two idle times differ by client network, so at least one of them is not the provider's proxy. Either
way an idle connection is gone within minutes and without a close frame: the 15 s ping of the design is
required, and a ping every 170 s was already enough from the worse of the two networks.

Limits of this evidence: one sandbox, one region, one evening, 40 minutes. Nothing here says a connection
with pings lives for hours; the Hobby plan ends a session at 45 min.

## 5. Stopped sandboxes and network policy

- A stopped non-persistent sandbox **stays**: it is listed with `status: stopped`, answers by name and by
  session id, and blocks its name. The two sandboxes of the first spike were still listed a day later.
  `DELETE` removes it; after that the session id is `404`.
- `{"mode":"allow-all","deniedCIDRs":[…]}` is refused (`400`). `{"allow":["*"],"subnets":{"deny":[…]}}` is
  accepted, at create and on a running session, and is stored as `mode: custom`, `allowedDomains: ["*"]`,
  `deniedCIDRs`. Probed from inside: `example.com` over HTTPS and HTTP answered, an address in a denied
  range did not, its neighbour outside the range did.
- `custom` without `allow` (only `subnets.deny`, or `{}`) blocks everything.
- `169.254.169.254` did not connect in any mode, `allow-all` included.

## Not answered

- `429`, `402` and `image_not_ready` bodies.
- Everything about custom images (section 3).
- WebSocket lifetime past 40 minutes; behaviour under load.
- Whether a deleted running sandbox's VM stops at once (the API forgets it at once).
