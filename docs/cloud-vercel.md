# The Vercel Sandbox backend: operator guide

**Use this when** you run sandboxes at Vercel Sandbox, through `--backend vercel`, the Rust
SDK or `sandcrab server`: credentials, config, cost and what is verified. In
[execution.md](execution.md#backends) it is the **Vercel** row of the backend tables; the
local backends are [hosting.md](hosting.md).

`--backend vercel` (and `backend = "vercel"` in a server config) runs every sandbox as a
microVM at a cloud provider, Vercel Sandbox. Nothing runs on your host but `sandcrab` itself:
no Docker, no KVM. This page is for the person who sets it up and pays for it.

- Design, with what was built differently: [design/cloud-backend-vercel.md](design/cloud-backend-vercel.md#as-built-what-changed-against-this-design).
- A server on this backend, as its clients see it: [server.md](server.md#the-vercel-backend-synced-mounts).
- What `multi_tenant_safe = true` rests on: [hosting.md §6](hosting.md#what-multi_tenant_safe--true-rests-on).
- Every suite that ran, and the live runs: [reviews/vercel-backend-results.md](reviews/vercel-backend-results.md).

**State, 2026-12-03.** Verified against real sandboxes in both modes, on the Hobby plan, one
sandbox at a time: `crabd` **uploaded** into the provider's managed image (three green runs of
the live suite, the last on the integrated branch), and `crabd` carried by the `base`
**template image** pushed with `templates/push-vercel.sh` (one green run of the suite, and one
more of its spawn test). Read [Not verified](#not-verified) before you rely on anything else.

## What you get, and what you give up

| | Local backends | Vercel |
| --- | --- | --- |
| Where a sandbox runs | Your host | A provider microVM (`linux/amd64`), region `iad1` by default |
| Isolation | Docker: shared kernel. libkrun, Firecracker: a microVM you run | `hardware_isolated = true`, `multi_tenant_safe = true`: the provider's microVM |
| Host folders | Shared live (Docker, libkrun) or copied through a drive (Firecracker) | **Synced**: copied in at spawn, copied back on demand and at destroy. Stale in between |
| Lifetime | A TTL is optional | **A TTL is required**; the provider's session limit caps it (45 min on Hobby, 24 h on paid plans) |
| Resources | The template's | The provider's sizes: 1 or an even number of vCPUs, **exactly 2048 MiB per vCPU**, 64 GB disk |
| Network | `disabled`, `unrestricted` | The same two, and `egress_restricted` with a domain allowlist (Rust SDK only) |
| Published ports, forwards, self-test | Yes | **No**: each is refused by name |
| Spawn | 0.2 to 1.5 s ([README](../README.md#status)) | **2.6 to 3.8 s** in image mode through a relay (about 1.5 s of it provider calls); 5.8 to 8.2 s in upload mode |
| A warm tool call | A local socket | About 20 ms (p50 17 to 22 ms, measured from one host) |
| Cost | Your host | The provider bills every sandbox for as long as it runs |

There is never a fallback: this backend runs only when you name it.

## Prerequisites

| What | Notes |
| --- | --- |
| A provider account, a **project that holds nothing else**, and an access token | Sandcrab lists, stops and deletes sandboxes in that project by name prefix. The team id (`team_...`) and project id (`prj_...`) go in the config; the token never does |
| A static `linux/amd64` `crabd` from the same build as `sandcrab` | `scripts/build-crabd.sh x86_64`. Needs the Rust target `x86_64-unknown-linux-musl` and `musl-tools` (Linux) |
| Image mode: Docker with `buildx`, and the provider's CLI to log Docker in to its registry | On the machine that pushes the template images, not on the server. `linux/amd64` images build on an arm64 Mac too (emulated) |
| `sandcrab` built with the `vercel` feature | On by default in `sandcrab-cli`. In the Rust SDK it is opt-in: `sandcrab-sdk = { features = ["vercel"] }` |
| Outbound HTTPS from the host to the provider's API and to the sandboxes' port URLs | The API calls honour `HTTPS_PROXY`; the WebSocket to a sandbox does not use a proxy |

## Credentials

The token is read once at start, from one of two places, and from nowhere else:

- the environment variable `SANDCRAB_VERCEL_TOKEN`, or
- a file named by `token_file` in the config. The file must be mode `0600` and belong to the
  user `sandcrab` runs as; a file that group or others can read is a start error.

It is never a command-line flag and never a key in a config file. Sandcrab keeps it in memory
behind a type that prints as redacted, and does not log it, put it in an error, or send it to
a client or a sandbox. The same holds for each sandbox's port URL and its `crabd` token: they
exist only in the memory of the process that created the sandbox.

Treat the team id and the project id as private too: keep them out of bug reports and logs
you share.

## Config

The `[vercel]` table. For the CLI it lives in a file of its own (`--vercel-config FILE`,
`SANDCRAB_VERCEL_CONFIG`, else `<state root>/vercel.toml`); for a server it sits in the server
config. Unknown keys are refused.

Image mode, the default (the image entry is what `templates/push-vercel.sh` prints):

```toml
[vercel]
team_id = "team_..."
project_id = "prj_..."
token_file = "/home/dev/.sandcrab/vercel-token"   # 0600; or leave out and set SANDCRAB_VERCEL_TOKEN
region = "iad1"
max_session_secs = 2700                           # your plan's session limit; 2700 is Hobby

# One entry per template: the image at the provider, by digest (a tag is refused; a bare
# repository name is looked up in the project above), and the image's ENV.
[vercel.images.base]
image = "sandcrab-base@sha256:<64 hex digits>"
env = [
  "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
  "HOME=/home/sandcrab",
  "XDG_CACHE_HOME=/home/sandcrab/.cache",
  # ... the rest of the image's ENV
]
```

`crabd prepare` starts `crabd serve` with a cleared environment, so the image's `ENV` reaches
commands only through `env`: commands get it with the caller's env on top, as on Docker. The
provider's registry holds the image, not this host, so the `ENV` is recorded when the image is
pushed. An entry can also be the reference alone (`base = "sandcrab-base@sha256:…"`, the older
form): commands then run without the image's `ENV`, with `HOME` in the working directory,
which is a synced mount, and `doctor` warns.

Upload mode, for development (no push needed), replaces the image table with:

```toml
crabd = "upload"
crabd_path = "/home/dev/sandcrab/target/x86_64-unknown-linux-musl/release/crabd"
crabd_sha256 = "<64 hex digits, printed by scripts/build-crabd.sh x86_64>"

[vercel.images]
base = "vercel/sandbox/universal@sha256:<64 hex digits>"   # the managed image
```

| Key | Default | Meaning |
| --- | --- | --- |
| `team_id`, `project_id` | required | The account's ids |
| `token_file` | none | See [Credentials](#credentials) |
| `region` | `iad1` | The provider region |
| `max_session_secs` | `86400` | The plan's session limit. A TTL may be at most this less 120 s. **Set it to your plan's**: a create that asks for more is refused by the provider |
| `default_vcpu` | `2` | **Has no effect yet.** It is read and checked (1 or an even number), but a spawn takes its vCPUs from the caller, else from the template. Leave it out |
| `crabd` | `"image"` | How `crabd` gets in: `"upload"` or `"image"` ([below](#how-crabd-gets-in)) |
| `crabd_path`, `crabd_sha256` | none | Upload mode: the static `crabd` on this host and its SHA-256. A file that does not match is never uploaded |
| `[vercel.images]` | none | One entry per template you spawn: `image` (by digest) and the image's `env`, or the reference alone. A template without an entry is `TEMPLATE_ERROR` |
| `sandbox_user` | `1001:1001` | Who `crabd serve` and every tool run as in the sandbox. Not root |
| `command_user_uid` | `0` in image mode, `1000` in upload mode | The uid the provider runs commands as: the image's `USER`, root when it sets none (Sandcrab's template images). When it is not root, `crabd prepare` and `crabd seal` go through the image's `sudo`, which that user must have. Refused as a sandbox user. Set it only for an image of your own with a `USER` |
| `allow_command_user` | `false` | Allow that uid as a sandbox user anyway. Tools are then root in the sandbox |
| `crabd_port` | `7070` | The one port a sandbox exposes |

Two more keys, `api_base` and `reconnect_budget_secs`, exist for tests against a stand-in
provider on loopback; do not set them.

**The image entry in image mode** is a template image with `crabd` in it, pushed by
[`templates/push-vercel.sh`](#push-a-template-image). The provider boots it with its
`WORKDIR`, runs commands as root (the template sets no `USER`), and Sandcrab's tools run as
`sandbox_user` with the entry's `env`. The image has no `sudo` and needs none.

**The image entry in upload mode.** `crabd` is uploaded, so the image only has to be one the
provider boots and that has `sudo` for its command user. That is the provider's managed image.
Pin it by the digest the provider reports; the reference the live tests use is the constant
`MANAGED_IMAGE` in
[`crates/sandcrab-backend-vercel/tests/vercel_e2e.rs`](../crates/sandcrab-backend-vercel/tests/vercel_e2e.rs).
The shipped templates (`base`, `ts-dev`, ...) are **names** here: the sandbox gets the image
you map the name to, not the template's Docker image, so on the managed image a `ts-dev`
sandbox has whatever that image has. Its `ENV` is not read from anywhere: give the entry an
`env` list yourself (the table form above) with a `HOME` outside the working directory.
Without `env`, `HOME` is the working directory, a synced mount, and `doctor` warns.

### How `crabd` gets in

| Mode | What happens at every spawn | State |
| --- | --- | --- |
| `crabd = "image"` (the default) | The image under `[vercel.images]` already carries `crabd` at `/opt/sandcrab/crabd`; after create the backend compares the image digest and `crabd`'s version. Only the token and the prepare config are uploaded (under 1 KB) | **Verified** 2026-12-03 with the `base` template |
| `crabd = "upload"` | The backend checks the local `crabd` against `crabd_sha256` and uploads it with the token (a 3.4 MB archive) | **Verified.** Costs most of the spawn time |

Upload is never chosen for you: a missing image is an error, not a reason to upload.

### Push a template image

`templates/push-vercel.sh` builds one layer on the template image this host has built and
pinned ([template-pins.md](template-pins.md#pushing-a-template-image-to-the-vercel-registry))
that adds the pinned static `crabd` at `/opt/sandcrab/crabd`, for `linux/amd64`, and pushes
it. It refuses a template image without a host-local pin or that is not the pinned one, and a
`crabd` whose SHA-256 is not the one you give. Use the `crabd` of the same build as the
`sandcrab` that will spawn from the image: `hello` must report its version.

```bash
# 1. The template image for linux/amd64, pinned on this host.                [run: mac-m2]
templates/build.sh --platform linux/amd64 base
# 2. Docker logged in to the provider's registry (a token for about 12 h).    [run: by the owner]
vercel vcr login docker --scope <team-slug> --project <project>
# 3. Build, push, print the reference and the config line.                    [run: mac-m2]
templates/push-vercel.sh --repo vcr.vercel.com/<team-slug>/<project>/sandcrab-base \
  --crabd <path>/crabd --crabd-sha256 <64 hex digits> base
```

The registry path is `vcr.vercel.com/<team-slug>/<project>/<name>`: the team **slug** and the
project name, not their ids (ids are refused). The script prints the reference with its
registry digest and the `[vercel.images.<template>]` entry: the bare repository name, which the
provider looks up in the config's project, and the image's `ENV` (`Config.Env`); `<team-slug>/<project>/<name>@sha256:…` also works
and names the project itself. The local image is removed after the push (`--keep-local`
keeps it). Measured on `mac-m2`: build and push of the 75 MB `base` image in 8 s.

After a push the registry prepares the image for the provider: `vercel vcr image ls <name>`
shows `Preparing`, then `Ready` (`base` was `Preparing` 5 s after its push). A create before
that is refused with `image_not_ready` (`TEMPLATE_ERROR`). In the run of 2026-12-03 creates
20 s and 4 s after a push were accepted, so the refusal itself was never seen. Old images cost
registry storage; delete them with `vercel vcr image delete`.

## Check, then run

Each command below names where it was run. "Live" means against the real provider on
2026-12-03 from `kvm-dedicated` (Hobby plan, upload mode); the output is in
[reviews/vercel-backend-results.md](reviews/vercel-backend-results.md#live-run).

```bash
# 1. The static crabd. Prints its path and SHA-256, for the config (upload mode) or for
#    templates/push-vercel.sh (image mode).   [run: kvm-dedicated]
scripts/build-crabd.sh x86_64

# 2. The token, in a file only you can read (or export SANDCRAB_VERCEL_TOKEN instead).
#    [not run as written: every run here passed the token through the environment]
install -m 0600 /dev/null ~/.sandcrab/vercel-token && $EDITOR ~/.sandcrab/vercel-token

# 3. Check the setup. One list call to the provider; creates nothing.   [run: live]
sandcrab doctor --backend vercel --vercel-config vercel.toml

# 4. One sandbox, one command.   [run: live]
sandcrab --backend vercel --vercel-config vercel.toml \
  run -t base --vcpu 1 --memory-mb 2048 --ttl 300 -- 'uname -a'
```

`doctor` prints one line per check:

| Check | Fails when |
| --- | --- |
| `vercel:config` | The file does not parse, has an unknown key, or an image without a digest |
| `vercel:crabd` | Upload mode: `crabd_path` is missing or its SHA-256 is not `crabd_sha256`. Image mode: never; it says what the images must carry |
| `vercel:token`, `vercel:project` | No token, a token file with open permissions, or the provider refuses the list call (a bad token is `403` there, not `401`) |
| `vercel:image:<template>` | Never; it **warns** for each template on this host without an entry (spawns from it are refused), and for an entry without `env`: in image mode push it again and use the entry printed, in upload mode give the entry an `env` list with a `HOME` outside the working directory. Whether the provider has an image is first seen at a spawn |
| `vercel:session` | Never: it prints the longest TTL your `max_session_secs` allows |

**Resources.** `--vcpu` and `--memory-mb` are not optional in practice. The shipped
templates ask for less memory than the provider's fixed 2048 MiB per vCPU (`base`: 512 MiB),
and the backend does not round a request up: a spawn with the template's own resources is
refused before anything is created, and the error names the value to ask for. Valid pairs:
1 vCPU and 2048 MiB, 2 and 4096, 4 and 8192, and so on in even vCPU counts up to your plan's
maximum.

**TTL.** `--ttl` defaults to 1800 s. `--keep` without a TTL is refused. The provider session
is created with the TTL plus 120 s, so Sandcrab destroys the sandbox first, with time to copy
back, and the provider is the backstop.

## Synced mounts

A host folder cannot be shared with a machine in the cloud, so it is copied.

| When | What |
| --- | --- |
| Spawn | Every mount is copied in, minus its ignore patterns. Over a limit, the spawn fails before a sandbox is created |
| While it runs | The host copy is stale. Host edits do not reach the sandbox |
| On demand | `Sandbox::sync_out` (Rust), `sandbox.sync()` (TypeScript), `sandbox.sync` (server API) copy read-write mounts back; the sandbox keeps running |
| Destroy | Read-write mounts are copied back first. If that fails, the destroy fails and **the sandbox stays** until its TTL: it holds the only copy. Destroy with sync `skip` to discard |
| TTL expiry | One more attempt, then the sandbox is destroyed; what was lost is reported |
| The sandbox died (the provider ended it) | Nothing comes back. The host folder is intact and as old as the last sync |

- A **read-only** mount is copied in, sealed in the sandbox (a write fails with `EROFS`) and
  never copied back.
- A registered workspace is synced without asking. An **ad-hoc host folder** needs
  `delivery: synced` said out loud; without it the mount is refused, because its contract on
  every other backend is "live".
- If the host folder of an ad-hoc mount changed since it was copied in, the copy back is
  refused as a **conflict** and nothing is written; `on_conflict: overwrite` forces it.
- **Ignore patterns** (globs relative to the mount root; a trailing `/` means the directory and
  everything in it) apply in both directions. The default is empty: nothing is skipped.
  `node_modules/`, `target/` and `.venv/` are worth ignoring when the sandbox can rebuild them;
  traffic through the sandbox's port is billed.
- What a copy back never writes on the host (ignored paths, git's `hooks/` and `config`), and
  why: [server.md](server.md#what-a-copy-back-never-writes).

Limits, per mount (server: the `[sync]` table; Rust SDK: `sync_config` on the builder):

| Limit | Default |
| --- | --- |
| Bytes, uncompressed | 2 GiB |
| Entries | 200 000 |
| One file | 1 GiB |
| Syncs at once, per process | 8 |
| Deadline | 30 s plus 1 s per MiB |

Measured live: two small mounts copied back in 0.2 to 0.4 s; a spawn with three small mounts,
one of them sealed, took 6.7 to 7.3 s against 5.8 to 8.2 s without. The spike measured 15 MiB
in 3.1 s with plain `tar`. Nothing larger was measured with the built code.

## Through `sandcrab server` and the TypeScript SDK

Put the `[vercel]` table in the server config with `backend = "vercel"`
([server.md](server.md#the-vercel-backend-synced-mounts) has a full example and every
difference). The points an operator trips over:

- **One server per user.** The server reads and writes synced folders with its own rights, so
  it serves a synced mount only to a client with its own uid. Do not run this backend as one
  root service for several users; run one server per user, each with its own socket, state
  directory and token.
- **Mount roots still apply.** A synced mount must lie under a `[[mount_roots]]` entry.
- **A restart ends every run.** Port URLs and tokens live in the server's memory. A stop
  copies back and destroys; a new server with the same `state_dir` removes what a crashed one
  left at the provider before it listens, and does not start if that list call fails.
- **`max_ttl_secs` is capped** at `max_session_secs` less 120 s.

```ts
const sandbox = await client.createSandbox({
  template: "base",
  resources: { vcpu: 1, memoryMb: 2048 },
  mounts: [{ path: "/srv/sandcrab/run-42", mode: "rw", delivery: "synced", ignore: ["node_modules/"] }],
});
const report = await sandbox.sync();
await sandbox.destroy();
```

This path (a real `sandcrab server` with `backend = "vercel"`, driven by the TypeScript SDK)
was run **on a stand-in provider only** (`pnpm test:e2e:vercel`), not against the real one.
SDK side: [sdk-typescript.md](sdk-typescript.md).

## What is left at the provider, and how to clean up

Sandboxes are named `sc-<instance id>-<sandbox id>` and tagged. The instance id is 8 random
bytes kept in the state root (`vercel-instance-id`), so two installations sharing a project do
not touch each other's sandboxes.

- A normal destroy stops the session, then deletes the sandbox. Both are needed: a stopped
  sandbox stays listed, and keeps its name, until it is deleted.
- A process that crashes leaves its sandboxes running. The provider stops each at its session
  timeout (TTL plus 120 s). The next start with the same state root lists by its own prefix
  and stops and deletes them.
- A state root that never comes back leaves stopped sandboxes listed. They cost nothing while
  stopped; delete them in the provider's dashboard, or with a list by the name prefix `sc-`.

## Cost and quotas

Sandcrab adds no metering. What the provider's documentation said on 2026-12-02, and how the
backend meets it:

| Provider rule | Hobby | Paid plans | What Sandcrab does |
| --- | --- | --- | --- |
| Session length | 45 min | 24 h | Refuses a TTL the session cannot hold; `max_session_secs` |
| Concurrent sandboxes | 10 | 10 000 | Nothing queues: a refused create is `LIMIT_EXCEEDED` (or `UNAVAILABLE` for a plan or payment error) and the server keeps running |
| vCPUs allocated per minute | 20 to 40 | 150, rising to 5 000 | The same |
| Deletes | 20 per second | 20 per second | A limiter at 15 per second in front of stop and delete |
| Control-plane calls | 1 000 per minute | 10 000 per minute and up | Five calls per sandbox lifetime (create, file write, prepare, stop, delete), one more with a read-only mount, one per TTL change. No polling |
| Memory | billed while the sandbox runs | | Short TTLs. An idle sandbox bills like a busy one |
| Data transfer through the port | billed | | Gzip on every sync; ignore patterns |

One run of the live test suite (three sandboxes of 1 vCPU, each alive for 13 to 35 s) is about
one sandbox-minute and 40 control-plane calls. `sandcrab run` with one command kept its
sandbox alive for 7 s and took 8.4 s in all.

## Troubleshooting

| What you see | Why, and what to do |
| --- | --- |
| `memory_mb = 512 with vcpu = 1: memory is fixed at 2048 MiB per vCPU ...` | The template's own resources. Pass `--vcpu 1 --memory-mb 2048` (or `resources` in the SDK) |
| `POLICY_UNENFORCEABLE` on a spawn without a TTL | A session cannot be unbounded. Give a TTL |
| `POLICY_UNENFORCEABLE` on a mount | A live mount was asked for (say `delivery: synced`), or on a server the client's uid is not the server's |
| `TEMPLATE_ERROR` | No `[vercel.images]` entry for that template, the provider does not have the image (`404`, "Image not found."), or the image is still being prepared after a push (`image_not_ready`): wait until `vercel vcr image ls` shows `Ready` |
| A spawn fails with `executable_not_found` and `sudo` in the message | `command_user_uid` names a user other than root on an image without `sudo`. Leave it out for Sandcrab's template images |
| A spawn fails with `crabd in the sandbox is version ...` | The image carries a `crabd` from another build. Push the template again with the `crabd` of this `sandcrab` |
| A create refused with the plan in the message | `max_session_secs` is above your plan's limit, so the session asked for is too long |
| `403` from the provider at start or in `doctor` | The token is wrong or missing. The provider answers `403` for that, never `401` |
| `CONNECTION_LOST` on a call | The link to the sandbox dropped while the call was in flight. It may have run; nothing is sent again. The next call reconnects (up to 30 s) |
| `sandbox.destroyed` with `backend_exit` | The provider ended the session (its timeout, or a stop from outside). Read-write mounts since the last sync are lost |
| A destroy that fails with `SYNC_FAILED` | The copy back failed and the sandbox was kept. Sync again, or destroy with sync `skip` |
| Spawn takes 6 to 8 s | Upload mode: the `crabd` archive (3.4 MB) is sent at every spawn. The provider's own share is about 2.5 to 3.5 s (create 0.5 to 0.8 s, the upload 1.3 to 2.3 s, `crabd prepare` 0.3 s, then the connection). Image mode avoids the upload: create 0.9 to 2.1 s, the bootstrap files 0.3 s, `crabd prepare` 0.3 s, then the connection 0.4 to 0.6 s |

## Not verified

Everything in this list is built, and none of it has been shown to work against the real
provider. The list for the whole branch, with the suites that did run, is in
[reviews/vercel-backend-results.md](reviews/vercel-backend-results.md#not-verified).

- **Image mode, in part.** Verified with the `base` template only (one full run of the live
  suite, one more of its spawn test). Not seen: the `image_not_ready` answer (its mapping is
  tested against the documented shape), how long a larger image stays `Preparing`, the other
  templates as images, a `crabd` version mismatch from a real image, and an image of your own
  with a `USER` and `sudo` (`command_user_uid` set) through Sandcrab.
- **The 2 s spawn target.** Image mode: 2.6 to 3.8 s through a relay on a second host. The
  provider calls alone took about 1.5 s (2.6 s once, with a 2.0 s create) and the connection
  0.4 to 0.6 s more, so a host near the region without a relay should be close to 2 s; no such
  run was made. Upload mode: 5.8 to 8.2 s.
- **Scale and time.** Only a handful of sandboxes ever ran, a few at a time, none for longer
  than a few minutes through Sandcrab (a bare WebSocket was held for 39 minutes in a spike). No
  connection older than that, no 2 h idle, no create burst, no mass destroy, no real `429` or
  `402` answer (the mapping of both is tested against assumed bodies), no cost figure.
- **Real connection drops.** Reconnect was tested live in one way only: `crabd` silenced for
  12 s. A network cut, and a long process across a drop, were not.
- **`sandcrab server` on the real provider**, and the TypeScript SDK through it: run on a
  stand-in provider only.
- **Paid plans**: sessions past 45 minutes, more than 10 sandboxes, regions other than `iad1`,
  more than 1 vCPU per sandbox against the real provider.
- **The seal of a read-only mount against a determined sandbox user**, on the provider: a
  direct write, `sudo -n` and `umount` are checked live; a write through a directory handle
  taken before the seal, and a rename of a parent directory, are shown on a Linux host only.
- **A case-insensitive host filesystem** (macOS): the rule that a copy back never reaches an
  ignored path under another spelling is tested on Linux with a stand-in, not on APFS.
- **`token_file`**: the mode check is unit-tested; every live run passed the token through
  the environment.
- **The manual workflow** `e2e-vercel.yml` has never run on GitHub: its environment and
  secrets do not exist yet.
- **The provider's own guarantees**: its isolation between microVMs, its egress enforcement
  and its TLS termination were used, not examined.
