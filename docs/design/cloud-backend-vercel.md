# Cloud backend on Vercel Sandbox: design

Status: **implemented** (2026-12-03), for issue #3, in **upload mode**; image mode is built but not verified.
This was the build contract for the `vercel-backend` flow ([plan](../plans/vercel-backend.plan.mdx),
[flow](../plans/vercel-backend.flow.yaml)). The sections below are the design as approved, with the facts the
provider spikes added; where the code differs, the table that follows says so. Operator guide:
[cloud-vercel.md](../cloud-vercel.md). Review: [vercel-backend-review.md](../reviews/vercel-backend-review.md).
The spike that proved the approach is on branch `spike/vercel-backend` (`spikes/vercel-ws/RESULTS.md`).

Code references are `path` + item name, read at commit `69b12ce` (before the flow).

## As built: what changed against this design

| Topic | Design | As built |
| --- | --- | --- |
| How `crabd` gets in (§5.5, decision 3b) | A template image in the provider's registry, by digest; upload for development only | As designed, **both modes verified** (2026-12-03). `templates/push-vercel.sh` pushes the pinned template image plus `crabd` (step `template-image`); the `base` image booted by digest and passed the live suite. The registry path is `vcr.vercel.com/<team-slug>/<project>/<name>`; the config may name the image by its bare repository name, which the provider looks up in the config's project. Upload mode stays for development |
| Who runs `crabd prepare` and `crabd seal` (§5.3) | `sudo: true` | **Only when the command user is not root.** On a template image (no `USER`, no `sudo`) the provider runs commands as root and `sudo: true` is `400 executable_not_found`, so the first image-mode spawn failed. `command_user_uid` now defaults by mode: 0 in image mode, 1000 in upload mode (the managed images) |
| Spawn without mounts (§5.3) | Under 2 s from the region's neighbourhood | **Image mode: 2.6 to 3.8 s** through a relay (three spawns on 2026-12-03); the provider calls alone 1.5 s (create 0.9 s, bootstrap files 0.3 s, `crabd prepare` 0.3 s; 2.6 s once, with a 2.0 s create), then connect, `auth` and `hello` 0.4 to 0.6 s. Upload mode: 5.8 to 8.2 s, the provider calls about 2.8 s of it (the 3.4 MB upload 1.44 s). Numbers in [ci.md](../ci.md#live-vercel-e2e-e2e-vercelyml). The target is not shown: no run without the relay was made; flow step `e2e-live` stays open for it |
| Resources (§5.4) | Memory fixed at 2048 MiB per vCPU; another `memory_mb` is refused | As designed, with a consequence the design did not spell out: the shipped templates ask for less (`base`: 512 MiB), so **a spawn from a template's own resources is refused**. Callers pass resources (`--vcpu 1 --memory-mb 2048`, `resources` in the SDKs). Template manifests were not changed: they serve every backend |
| `default_vcpu` (§5.6) | vCPUs of a sandbox whose caller names none | Read and validated, but **not used**: a spawn takes the caller's `vcpu`, else the template's. Found while writing the operator guide; in the ROADMAP backlog |
| Who a server serves (§3.1, §8) | Unchanged: peer uid, ownership per uid, mount roots | **One server per user for synced mounts** (review H1): the server reads and writes the host folder with its own rights, so a synced mount and `sandbox.sync` are served only to a client whose uid is the server's effective uid; any other gets `POLICY_UNENFORCEABLE`. Sandboxes without mounts are still served to every allowed uid |
| Copy back (§3.4) | Ignored paths are left alone; nothing about git | **Git's control files are kept on copy back** (review M1): `hooks/`, `config`, `config.worktree` and `commondir` of every `.git` directory stay as they are on the host unless `[sync] allow_git_control_writes = true`. The mirror also refuses a name that the host filesystem resolves to another spelling of an existing entry |
| Tar extensions (§3.3) | Not mentioned | Refused at the header (review H2): a long-name or long-link entry over the path limit, every pax and GNU sparse entry, more than two extension entries in a row. Every entry counts against the byte limit, ignored or not |
| `ReadOnly` seal (§3.1, R4) | Open: the command user has `sudo` | `crabd prepare` starts `crabd serve` as a second user (`sandbox_user`, default `1001:1001`) who is not in `sudoers`, in `/`; `crabd seal` refuses a mount the sandbox user could move away (review M2). The provider's command user (`command_user_uid`: root in image mode, 1000 in upload mode) is refused as a sandbox user unless `allow_command_user = true` (review L1). On the `base` template image (no `sudo` at all) the seal held live: `EROFS`, no `sudo`, no remount, no `umount` for the sandbox user |
| `set_ttl` (§5.7) | `extend-timeout` by the difference | The same, and it made the SDK's call **async**: `Sandbox::set_ttl` and `Sandcrab::set_ttl` in `sandcrab-sdk` await the provider's `extend-timeout` before the new TTL counts (`VercelBackend::set_ttl`). A source-level change for Rust SDK callers on every backend (add `.await`); core's `SandboxManager::set_ttl` is still synchronous and does not reach the provider |
| TypeScript error names (§3.6) | `ConnectionLostError` | Its `code` is **`SANDBOX_CONNECTION_LOST`**, not the wire name `CONNECTION_LOST` (-32110): the SDK already used `CONNECTION_LOST` for the client's own connection to the server (`ConnectionError`). Two classes, two codes |
| List page size (§5.2) | Not stated | Pages of at most 50: the provider refuses a larger `limit` (found live) |
| Reconnect budget (§6) | 30 s, fixed | 30 s; `[vercel] reconnect_budget_secs` shortens it, accepted against a loopback `http://` provider only (tests) |
| WebSocket upgrade, host side (§4) | `tokio-tungstenite` with rustls | The upgrade is hand-written (`httparse`, `sha1_smol`) over `tokio-rustls` with the `ring` provider and webpki roots; `tokio-tungstenite` without its `handshake` feature frames the messages. No `aws-lc-rs` in the tree |
| Server restart (decision 5) | Ends every cloud run; measured in the soak | Ends every cloud run; a new server with the same state directory reaps what the old one left. **Not measured**: the soak did not run |
| Soak (§10, R1, R5, R6, R9, R14) | Once, by hand: 200 sandboxes, a 2 h idle connection | **Deferred**: it exceeds the plan the flow ran on (10 concurrent sandboxes, 45 min sessions). Those risks stay open; see the flow step and [cloud-vercel.md](../cloud-vercel.md#not-verified) |
| `egress_restricted` (decision 4) | Enforced for the Rust SDK only | As decided: the server API and the TypeScript SDK do not offer it yet |

What was verified, where, and what was not: [cloud-vercel.md](../cloud-vercel.md#not-verified).

## Words and scope

The **provider** is Vercel Sandbox: one Firecracker microVM per sandbox, driven by a REST API. A provider
**session** is one run of a sandbox VM. The **port URL** is the public HTTPS URL the provider gives an exposed
guest port. A **synced mount** is a host directory copied into the sandbox at spawn and copied back on demand
and at destroy; a **live mount** is one shared with the guest (bind mount, virtio-fs).

In scope: workspace sync as a core concept, `crabd serve --ws`, the crate `sandcrab-backend-vercel`, reconnect
for the control connection, provider credentials in the server config, a pinned image that carries `crabd`,
on-demand e2e against a real sandbox.

Out of scope (issue #3): other providers, provider snapshots, provider drives, persistent provider sandboxes.
Also not in this milestone: forwards and published ports on this backend, delta sync, a sandbox that outlives
a server restart.

Scale to design for: one `sandcrab server` handing out sandboxes to thousands of users. Security posture: sane
defaults for a small number of operators, no enterprise machinery.

## 1. Overview

```text
 client (SDK)            host: sandcrab-server                          provider
┌────────────┐  Unix   ┌──────────────────────────┐  HTTPS (REST)   ┌──────────────────────┐
│ control    │◄───────►│ SandboxManager           │────────────────►│ control plane        │
│ processes  │ socket  │  sync engine (core)      │  create / stop  │  create, stop, list  │
└────────────┘         │  sandcrab-backend-vercel │                 └──────────┬───────────┘
                       │   owned REST client      │  WSS, port URL  ┌──────────▼───────────┐
                       │   WsConnector            │◄───────────────►│ microVM              │
                       │   AuthConnector (token)  │  crabd protocol │  crabd serve --ws    │
                       └──────────────────────────┘                 │   └ crabd supervise  │
                                                                    └──────────────────────┘
```

Everything above the transport is the code every backend uses: the `auth` frame, `wait_ready`, the multiplexed
`CrabdClient`, one connection per process. The provider's own exec API starts `crabd` and nothing else.

## 2. Decisions

One recommendation per question, with the alternative that was rejected.

| # | Question | Decision | Rejected |
| --- | --- | --- | --- |
| 1a | Where sync lives | `sandcrab-core` (`sync` module) over any `Connector`; packing and safe unpacking in a new leaf crate `sandcrab-archive` shared by host and guest | In the backend crate: the next cloud backend would copy it, and three packers already exist in the tree |
| 1b | How it travels | Two native connection-level verbs in `crabd`, `workspace.import` and `workspace.export` (protocol 0.4) | `tar` through a process connection (the spike): needs `tar` in every image and has no safe unpack in the guest. The provider's file upload API: provider-specific, counts against the control-plane quota |
| 1c | Mapping onto mounts | Registered workspace mounts are synced without opt-in (the Firecracker rule today). Ad-hoc host mounts need `delivery: synced`; without it they are refused | Syncing ad-hoc mounts silently: their contract today is "live", so that is a downgrade |
| 1d | Conflicts | Read-write registered workspaces stay exclusively leased. Ad-hoc mounts: sync-out is refused when the host tree changed since sync-in | Sandbox wins silently |
| 2 | WebSocket in `crabd` | A fourth `ListenAddr`, binary messages as a byte stream, `tokio-tungstenite` without TLS features | A hand-written RFC 6455 parser on a public port; `fastwebsockets` (needs `hyper` for the upgrade) |
| 3a | HTTP client | Owned typed client on `reqwest` (rustls, already in the workspace) | Hand-written HTTP over `tokio-rustls` as the Firecracker client does over a Unix socket: TLS, chunked bodies and proxies are more code to own than they are worth. A provider SDK crate: none official |
| 3b | How `crabd` gets in | A template image in the provider's registry, referenced by digest. Upload per sandbox only as an explicit `crabd = "upload"` mode for development | A provider snapshot (expires, out of scope). Upload as a fallback when the image is missing: a silent downgrade of the pin |
| 3c | Credentials | `[vercel]` table in the server config; the token only from a `0600` file or the environment | Token inline in the config file |
| 4 | Lost control connection | Calls in flight fail with `CONNECTION_LOST` (may have run), never retried. The next call reconnects. A process whose connection drops is killed by the guest, as today | Automatic retry (calls are not idempotent). Re-attachable processes (a protocol of its own; follow-up if the soak shows drops) |
| 5 | Network default | `disabled`, sent as `deny-all` in the create call. `unrestricted` = `allow-all`. `egress_restricted` = `custom` with the allowed domains | Create with the provider default (`allow-all`) and tighten afterwards: leaves a window |
| 6 | Tests | A fake provider (loopback HTTP) that starts an in-process `crabd` behind a real WebSocket runs in CI. Real sandboxes only by `workflow_dispatch` | Real sandboxes on every push |
| 7 | Port URL | The `crabd` token is the guard, final answer for v1. URL and token stay in server memory | The provider's private networking: plan-dependent and not verified, so not a default |

## 3. Workspace sync

### 3.1 Model

`BackendCapabilities::supports_host_dir_mounts` already says it: "When false, workspaces are copied in at
spawn and synced back at teardown". Firecracker does that inside its backend (`workspace.rs`: `pack_dir`,
`receive_export`, `commit`). This design makes the copy a core concept that any backend can ask for.

| Mount | Sync in (spawn) | Sync out | In the guest |
| --- | --- | --- | --- |
| `ReadWrite` | Whole tree, minus ignores | On demand, and at destroy | Writable |
| `ReadOnly` | Whole tree, minus ignores | Never | Sealed: bind-remounted read-only after import; a write fails with `EROFS`. `crabd serve` runs in `/` and holds nothing of the tree from before the seal, and `seal` refuses a mount the sandbox user could move away by renaming a directory above it (review M2) |

- **Multi-mount**: every mount syncs on its own, in the order given. No atomicity across mounts. The nesting
  and duplicate rules of `resolve_mounts` and `MountPolicy::resolve` are unchanged.
- **`default_cwd`**: unchanged precedence (argument, first read-write mount, template workdir). `crabd` is
  started after the mount roots exist.
- **Guest path**: registered workspaces at their `guest_path`; ad-hoc host mounts at the same absolute path
  as on the host, as today. `FORBIDDEN_GUEST_PREFIXES` still apply.
- **Leases**: a read-write registered workspace stays `LeasedRw` for the sandbox's life, so the host cannot
  change it. Its generation is bumped on every committed sync-out.
- **User**: a synced backend ignores the server's "run as the client's uid" rule (it exists for file ownership
  on live mounts). Sandboxes run as the image's user unless `user` is given. Files unpacked on the host belong
  to the server process; modes are masked (`mask_mode`).
- **No sync-in during a run.** The host copy of a read-write mount is stale until a sync-out.

New core capability: `supports_sync` (on-demand sync through `crabd`). `supports_host_dir_mounts` keeps
meaning "live". The server's `Capabilities.supports_host_dir_mounts` is filled from `supports_host_mounts`
today (`control.rs`), so for clients it means "ad-hoc mounts are served". It keeps that meaning for 1.0
clients; 1.1 adds two exact fields beside it (§3.6).

Firecracker keeps its drive-based copy. It moves to the shared staging and commit code, nothing else.

### 3.2 Wire: protocol 0.4

Two connection-level verbs, each on its own authenticated connection, like `process.open`.

| Verb | Params | Then |
| --- | --- | --- |
| `workspace.import` | `guest_path`, `mode` (`rw` / `ro`), `owner` (`uid:gid`), `compression` (`none` / `gzip`), `limits` | Ack. Host sends the archive in chunks. Guest answers one final frame: entry and byte counts, or an error |
| `workspace.export` | `guest_path`, `ignore`, `compression`, `limits` | Guest runs the existing stat-only `precheck`, then acks with the entry count and apparent size. Guest sends chunks, then one final frame with the totals |

- **Chunks**: `u32` big-endian length, then that many bytes, at most 256 KiB. Length 0 ends the archive. A
  WebSocket has no half-close, so the end must be in the stream. A sender that fails mid-way closes the
  connection; the receiver treats a missing end chunk as a failed sync.
- **Archive**: `sandcrab-tar-v1` (`sandcrab_protocol::init::archive`), unchanged. Gzip at level 1 is the
  default on this backend: traffic through the port URL is billed.
- **Import** is refused unless `guest_path` is absent or an empty directory, and is created beneath a root the
  guest daemon was started with (`crabd serve --sync-root <path>`, repeatable). No other path can be imported
  to or exported from.
- `hello.features` gains `workspace.sync`. The host needs it only when a spawn has synced mounts.
- `PROTOCOL_VERSION` becomes `0.4`: new connection verbs, as 0.2 and 0.3 were. Nothing is removed.

`serve --ws` is a transport, not a protocol change.

### 3.3 One archive crate, both directions hostile

New crate `sandcrab-archive` (std, `tar`, `flate2`, `globset`; no Tokio, no workspace crate besides
`sandcrab-protocol` for the format constants). It takes over:

- `unpack_safe`, `UnpackLimits`, `mask_mode` from `sandcrab-core::archive` (core re-exports them, so paths
  in the Firecracker backend keep working);
- `pack_tree`, `scan_tree`, `check_fits` from `sandcrab-guest::init::export`;
- `pack_dir` from `sandcrab-backend-firecracker::workspace`, as the same function with an `owner` argument.

Safety, identical on the host and in the guest:

| Threat | Rule (existing `unpack_safe`, now also in the guest) |
| --- | --- |
| Path traversal | Absolute paths, `..`, NUL, over-long or over-deep paths reject the whole archive |
| Symlink escape on unpack | Every parent must be a real directory made by this unpack (`lstat`, never followed); files are created `O_CREAT \| O_EXCL` |
| Special entries | Only directories, regular files and symlinks. Hard links, devices, FIFOs, setuid and setgid bits reject the archive |
| Truncation | A missing end-of-archive marker rejects the archive |
| Symlink escape on pack | Symlinks are stored, never followed; the walk stays on one filesystem |
| Host root swapped | The host side packs and commits beneath the held root, re-checked with `verify_workspace_root` and `MountPolicy` exactly as a live mount is |

The host unpacks into a fresh staging directory beside the target, then commits: an atomic directory swap for
a `ManagedDir`, `mirror_apply` in place for a `HostDir` or an ad-hoc mount (not atomic, as documented for
Firecracker). `staging_dir`, `commit` and `mirror_apply` move from the Firecracker backend to `core::sync`.

### 3.4 Ignore rules and limits

- **Ignore**: a list of glob patterns per mount, matched against the path relative to the mount root
  (`globset`; a trailing `/` means the directory and everything in it). **Default: empty.** A sandbox without
  `.git` cannot run `git`, and one without `node_modules` must install first, so skipping them is the
  caller's choice. The docs suggest `node_modules/`, `target/`, `.venv/`.
- An ignored path is ignored in **both** directions, and `mirror_apply` leaves ignored host paths untouched.
  So a host `node_modules` that never went in is not deleted on the way back.
- Patterns match by bytes; the host filesystem may not (APFS folds case and normalises Unicode). The mirror
  refuses a staged name that the host resolves to an entry it lists under another spelling, and on macOS a
  name that matches a pattern only when case is ignored (review M1).
- Because `.git` is not ignored by default, the mirror keeps git's control files (`hooks/`, `config`,
  `config.worktree`, `commondir`, also beneath `modules/` and `worktrees/`) as they are on the host unless
  `[sync] allow_git_control_writes` is set. Not covered: a managed directory without ignore patterns (swapped
  as a whole), the Firecracker drive copy, and everything else in a tree that a host tool may execute.
- **Limits**, checked by a stat-only walk before the first byte is sent, and again by the receiver:

| Limit | Default | Where set |
| --- | --- | --- |
| Bytes per mount (uncompressed) | 2 GiB | `[sync] max_bytes` |
| Entries per mount | 200 000 | `[sync] max_entries` |
| One file | 1 GiB | `[sync] max_file_bytes` |
| Syncs at once, whole server | 8 | `[sync] max_concurrent` |
| Deadline | 30 s + 1 s per MiB | derived, as `export_deadline` does |

Over a limit, a spawn fails before the sandbox is created, naming the mount and the limit. Sync is streamed
in 256 KiB chunks on a blocking thread; the server never holds an archive in memory.

### 3.5 Conflicts and partial failure

| Case | Rule |
| --- | --- |
| Sync-in fails | The spawn fails, the sandbox is destroyed, leases are released clean. The host is untouched |
| Sync-out on demand fails | Staging is discarded, the host is untouched, the sandbox keeps running. The call returns `SYNC_FAILED` per mount; retry is allowed |
| Sync-out at an explicit destroy fails | Three attempts. Then the destroy fails with `SYNC_FAILED` and **the sandbox stays** until its TTL: it holds the only copy. `destroy` with `sync: skip` destroys without syncing |
| Sync-out at TTL expiry fails | One more attempt, then the sandbox is destroyed. A registered workspace becomes `DirtySession`; the `sandbox.destroyed` event lists the mounts that were lost |
| The sandbox died first (provider stop, session limit) | Nothing to sync. `sandbox.destroyed` with reason `backend_exit` lists the read-write mounts as lost. The host copy is intact and stale |
| Several mounts, one fails | The others commit. The result lists each mount |
| Host tree of an ad-hoc mount changed since sync-in | The tree fingerprint (entry count, total size, newest mtime and ctime; `fingerprint` in the Firecracker backend, moved to core) differs: sync-out is refused with `CONFLICT`. `on_conflict: overwrite` forces it |
| Processes still writing during a sync-out | The copy is what `pack_tree` saw: a file that shrank is padded, one that grew is cut at its size at `stat`. One sync per sandbox at a time; a second is `CONFLICT` |

### 3.6 Public API

**Rust (`sandcrab-core`, `sandcrab-sdk`)**

- `WorkspaceMount` and `HostMount` gain `sync: Option<SyncSpec>`; `SyncSpec { ignore: Vec<String> }`.
  `HostMount` also gains `delivery: MountDelivery` (`Live`, the default, or `Synced`).
- `Sandbox::sync_out(SyncOutOptions { mounts, on_conflict }) -> SyncReport` (per mount: files, bytes, status).
- `Sandbox::destroy_with(DestroyOptions { sync })`; `destroy()` keeps syncing, as on Firecracker.
- `SandboxError::SyncFailed` and `SandboxError::ConnectionLost`.
- `BackendKind::Vercel`, serialized `vercel`. `Sandcrab::builder().vercel(VercelConfig)`, feature `vercel`.

**Server API 1.1** (a 1.1 server still serves 1.0 clients, `ServerHelloParams::check_version`)

| Change | Detail |
| --- | --- |
| `MountSpec.delivery` | `"live"` (default when absent) or `"synced"`. `live` on a backend without live mounts, or `synced` on one without sync, is `POLICY_UNENFORCEABLE` |
| `MountSpec.ignore` | String array, only with `synced` |
| `sandbox.sync` | `{ sandbox_id, paths?, on_conflict? }` to `{ mounts: [{ path, files, bytes, status }] }` |
| `sandbox.destroy` | Gains `sync`: `"required"` (default) or `"skip"` |
| `Capabilities` | Gains `mounts_live` and `mounts_synced`; feature string `sync` in `server.hello` |
| Error codes | `SYNC_FAILED` (-32109), `CONNECTION_LOST` (-32110, data `{ may_have_run: true }`) |
| `sandbox.destroyed` | Reason `backend_exit` is now sent; data gains `mounts_lost` |
| `server.hello.backend` | May be `vercel` |

Mount roots still apply: a synced mount reads and writes the host directory, so it must lie beneath an
allowed root at a sufficient mode.

**TypeScript SDK**: `mounts: [{ path, mode, delivery: "synced", ignore }]`, `sandbox.sync({ paths, onConflict })`,
`sandbox.destroy({ sync })`, `capabilities.mountsLive` / `mountsSynced`, errors `SyncFailedError` and
`ConnectionLostError`. The SDK checks the `sync` feature before it sends a synced mount, as it does for
`mounts` and `forwards`.

## 4. `crabd serve --ws`

| Part | Design |
| --- | --- |
| Listener | `ListenAddr::Ws(addr)`, a fourth transport beside Unix, TCP and vsock. Refuses to start without `--auth-token-file` |
| Handshake | HTTP/1.1 upgrade on path `/crabd` only; anything else is `404`. Head at most 8 KiB, 5 s to complete. Counted in the existing pre-auth budget (16 connections, oldest evicted) |
| Framing | Binary messages are chunks of one byte stream; message boundaries mean nothing. An adapter implements `AsyncRead + AsyncWrite`, so `preauth`, the `auth` frame, the multiplexer, `process.open` and the sync verbs run unchanged. A text message closes with 1003. Messages over 1 MiB close with 1009 |
| Auth | The existing `auth` frame, first bytes on the stream. The token is never in the URL, a header or a subprotocol: proxies log those |
| Keep-alive | Each side pings every 15 s. 45 s without any frame closes the connection. The host side does the same in `WsConnector` |
| Close | No half-close. End of stream is the close frame; a TCP reset is an error. Verbs that need an end marker carry their own (§3.2) |
| TLS | None in `crabd`. It terminates at the provider's proxy |
| Crate | `tokio-tungstenite` with default features off (no TLS, no `url`). The same crate on the host side, there with rustls. Budget: the static `crabd` grows by at most 400 KiB; CI records the size |

Measured on a port URL on 2026-12-02 (one sandbox, `iad1`, the first spike's bridge in front of `crabd serve
--tcp`; numbers in `spikes/vercel-contract/RESULTS.md`). The pings are required, not a precaution:

| Question | Measured |
| --- | --- |
| Idle, no frame in either direction | Cut, without a close frame. From `mac-m2` a TCP reset after 182 to 185 s (3 of 3). From `kvm-dedicated` a TCP FIN after 340 s (2 of 2). Which hop cuts is not known, and it does not matter: an idle connection does not survive minutes |
| Idle, client ping every 15 s | Open until the session ended, 39 min later (2 343 s, 156 pings, 156 pongs), on the echo path and through to `crabd` |
| Idle, client ping every 60, 150 or 170 s | Open for 700 s, then answered. A ping counts as traffic |
| Who answers a ping | The guest. The proxy forwards ping and pong frames and sends none of its own, so the host's pings also prove `crabd` is alive |
| Message size | One binary message of 32 MiB went through and came back as one frame. No limit found; the 1 MiB cap above is ours |
| Session end | At the session's `timeout`, to the second, every open connection gets a TCP FIN and no close frame (4 of 4, both client networks). The session then reads `stopped` with `stopReason: timeout`. The port URL answers `502` (`SANDBOX_NOT_LISTENING`) for some seconds, then `410` (`SANDBOX_STOPPED`), to an upgrade as well. So "FIN without a close frame, then `410` on reconnect" is how §6 recognises a dead sandbox before it asks the control plane |

## 5. `sandcrab-backend-vercel`

### 5.1 Crate

Crate map row for `AGENTS.md`:

| Crate | Role | Allowed Dependencies |
| :--- | :--- | :--- |
| `sandcrab-backend-vercel` | Cloud `RuntimeBackend` on Vercel Sandbox (one provider microVM per sandbox): owned REST client (create, get, list, stop, delete, extend timeout, network policy, file write, one bootstrap command), `WsConnector` to `crabd serve --ws` on the sandbox's port URL, synced mounts through core, orphan reaping by name prefix | `sandcrab-core`, `sandcrab-protocol`, Tokio, `reqwest` (rustls), `tokio-tungstenite` (rustls), `serde`/`serde_json`, `sha2`, `flate2`/`tar` (bootstrap upload), `thiserror`, `tracing`. **No** provider SDK crate, **no** `bollard`, **no** VMM code. Builds and tests without credentials |

`sandcrab-archive` gets a row too: std, `tar`, `flate2`, `globset`, `sandcrab-protocol`; no Tokio.

Modules: `api.rs` (REST types and calls, the only file with provider paths), `config.rs`, `backend.rs`
(spawn and destroy), `ws.rs` (`WsConnector`), `reap.rs`, `limits.rs` (rate limiters), `error.rs`.

### 5.2 REST calls

Base `https://api.vercel.com`, `Authorization: Bearer`, `teamId` as a query parameter. Every call below was
made against the real API on 2026-12-02 (`provider-contract`); the recorded exchanges are in
`crates/sandcrab-backend-vercel/tests/fixtures/`.

| Use | Call |
| --- | --- |
| Create | `POST /v3/sandboxes` with `name`, `projectId`, `image`, `ports`, `timeout` (ms), `resources.vcpus`, `region`, `networkPolicy`, `persistent: false`, `tags` (an object of string keys and values). Answers `sandbox`, `session` and `routes[]` (port, URL, subdomain). Unknown fields are refused |
| Status | `GET /v2/sandboxes/sessions/{sessionId}`. `404` once the sandbox is deleted |
| Bootstrap files | `POST /v2/sandboxes/sessions/{sessionId}/fs/write`, body a `tar.gz`, `Content-Type: application/gzip`, header `x-cwd` naming an **existing** directory to extract into (`fs/mkdir` creates one): the token file and the prepare config; in upload mode also `crabd` |
| Bootstrap command | `POST /v2/sandboxes/sessions/{sessionId}/cmd` with `wait: true` and `sudo: true`: `crabd prepare`, once. And `crabd seal`, once, when the spawn has read-only mounts. The answer is a stream of JSON lines; the last one carries `exitCode` |
| TTL change | `POST /v2/sandboxes/sessions/{sessionId}/extend-timeout` with `duration` (ms, added to the timeout) |
| Network policy | Set in the create body. `POST .../network-policy` is kept for a later live change |
| Destroy | `POST /v2/sandboxes/sessions/{sessionId}/stop` (needs `Content-Type: application/json` even with no body, else `415`), then `DELETE /v2/sandboxes/{name}?projectId=…` |
| Reap | `GET /v2/sandboxes?project=…&namePrefix=…&sortBy=name`, paginated by an opaque `cursor` (`pagination.next`, `null` at the end). `namePrefix` without `sortBy=name` is a `400` |

Create answers on `/v1` to `/v4` alike. The versions differ in one thing that was found: without `image`,
`/v2` boots the legacy Amazon Linux runtime and `/v3` the managed Ubuntu image. The backend always sends
`image`, and uses `/v3` because that is what the provider's own SDK (5.1.0) calls; every other call is `/v2`
there too. Errors are `{"error": {"code", "message", …}}` on every path.

The provider's exec API runs exactly two programs, both lifecycle steps of `crabd` itself. Every tool call,
process and file goes through `crabd`.

### 5.3 Spawn, step by step

1. Check the spec: refuse what the capabilities do not declare (`reject_unsupported`), refuse secrets, refuse
   `ports`, resolve the image for the template (§5.5), pre-check sync limits.
2. Take a slot from the create limiter (§5.7). `POST` create with the network policy already set.
3. Generate the token (`generate_auth_token`). Upload it with the prepare config.
4. Run `sudo crabd prepare`: it creates the mount roots owned by the sandbox user, then starts
   `crabd serve --ws 0.0.0.0:<port> --auth-token-file … --sync-root …` as that user and returns. This mirrors
   `crabd init` on microVMs: a privileged step, then an unprivileged daemon.
5. Return the handle. The manager awaits `wait_ready` through `AuthConnector(WsConnector)`.
6. Core syncs every mount in. For read-only mounts the backend then runs `sudo crabd seal <paths>`.

Verified 2026-12-02: `sudo: true` is not a provider privilege. It runs the image's own `sudo` binary as the
image's default user (process tree `sh` ← `sudo` ← `sandbox-init`), and answers `400 executable_not_found`
when the image has none. So step 4 needs `sudo` in the image, usable without a password by the user the
provider runs commands as (uid 1000 in the managed images: `ubuntu`, or `vercel-sandbox` on the legacy
runtime). Uploaded files belong to that user. See R4 for what this does to sealed read-only mounts.
As built (2026-12-03): on a template image the command user is root and there is no `sudo`, so steps 4
and 6 are sent without `sudo: true` when `command_user_uid` is 0 (the default in image mode).

On any error the backend stops and deletes what it created. Target for a spawn without mounts: under 2 s
from the region's neighbourhood (the spike measured 0.7 s create and 0.15 to 0.3 s connect).

### 5.4 Capabilities

| Capability | Value | Why |
| --- | --- | --- |
| `hardware_isolated` | `true` | One Firecracker microVM per sandbox, the provider's documented boundary |
| `multi_tenant_safe` | `true` | Tenants share no host that Sandcrab runs. Open question 1 |
| `supports_snapshots` | `false` | Out of scope |
| `supports_host_dir_mounts` | `false` | No live sharing in the cloud |
| `supports_sync` (new) | `true` | §3 |
| `supports_host_mounts` | `true`, synced only | Ad-hoc mounts with `delivery: synced` |
| `supports_forwards` | `false` | Not in this milestone; refused by name |
| `supports_tmp_options` | `false` | `/tmp` is the image's |
| `supports_process_limits` | `false` | No sandbox-wide cgroup under our control |
| `mount_identity_checked` | `false` | No host inode exists in the guest |
| `nproc_scope` | `Sandbox` | Own kernel |

Resources: `vcpu` must be 1 or an even number up to the plan's maximum. Memory is fixed at 2048 MiB per vCPU,
so a `memory_mb` that is not exactly that is refused. Disk is a fixed 64 GB; a larger `disk_mb` is refused.

### 5.5 Image, `crabd` and the pin

The provider boots any OCI image from its own registry, `linux/amd64` only, and does not run `ENTRYPOINT` or
`CMD`. So:

- Template images carry no `crabd` today: backends mount it at `/opt/sandcrab/crabd`. `templates/push-vercel.sh`
  builds a one-layer image on top of the pinned template image that adds the pinned static `crabd` at that
  path, pushes it to the provider's registry, and prints the reference **with its digest**.
- The server config maps template name to that reference: `[vercel.images] base = "<repo>@sha256:…"`. A
  reference without a digest is a start error. A template without an entry is `TEMPLATE_ERROR`.
- The entry also carries the image's `ENV` (`Config.Env`), which the script reads from the pushed image and
  prints: `[vercel.images.base]` with `image = "<repo>@sha256:…"` and `env = [...]`. `crabd prepare` clears its
  environment before it starts `crabd serve`, so the backend sends that `ENV` in the prepare config's `env`,
  with the caller's env on top, as the microVM backends do (#87). The reference alone is still accepted and
  sends no `ENV`. The entry copies the image's whole `ENV`, so it is safe to commit only when the image sets no
  secret in `ENV`: secrets belong in the caller's env, not in the image.
- After create, the backend compares the image the provider reports with the configured digest, and
  `hello.crabd_version` with its own version. A mismatch destroys the sandbox.
- `crabd = "upload"` (development only, explicit): the backend uploads a local `crabd` whose SHA-256 it checks
  against the pin first, as the microVM backends do, onto a managed image. It costs about 2 s per spawn. Never
  chosen automatically.

**Verified 2026-12-03 (`template-image`, risk R13 mostly retired).** In `provider-contract` the push failed:
the account token is not accepted by `docker login vcr.vercel.com` (`404` on `GET /v2/`), and the repository
path needs the team **slug** (ids are `NAME_INVALID`). With Docker logged in by the provider's CLI
(`vercel vcr login docker`, a 12 h token), `templates/push-vercel.sh` pushed the `base` template plus `crabd`
to `vcr.vercel.com/<team-slug>/<project>/sandcrab-base`, and a create with `sandcrab-base@sha256:…` (the bare
name resolves in the token's project) booted it and reported `<team-slug>/<project>/sandcrab-base@sha256:…`,
the same digest. On that image commands run as root (no `USER`; with `USER 1000` they run as uid 1000),
`WORKDIR` is the cwd, `ENV` applies, and there is no `sudo`, so `crabd prepare` and `crabd seal` are sent
without `sudo: true` there (`command_user_uid` defaults to 0 in image mode). Still open: the `image_not_ready`
body, never reached (`Preparing` lasted under 20 s for the 75 MB image), and a push from CI by OIDC. A missing
image is `404 not_found` ("Image not found.") at `/v2` and `/v3`.

### 5.6 Configuration and credentials

```toml
backend = "vercel"

[vercel]
team_id = "team_…"
project_id = "prj_…"
token_file = "/etc/sandcrab/vercel-token"   # 0600, owned by the server's user; or SANDCRAB_VERCEL_TOKEN
region = "iad1"
crabd_port = 7070
max_session_secs = 86400                    # the plan's session limit; caps limits.max_ttl_secs
default_vcpu = 2
sandbox_user = "1001:1001"                  # who crabd serve and every tool run as
# command_user_uid = 0                      # the provider's command user: default 0 in image mode
                                            # (template images, no sudo), 1000 in upload mode (sudo)
allow_command_user = false                  # may a sandbox run as that user (review L1)
# crabd = "upload"                          # development only

[vercel.images]
base = "<repo>@sha256:<digest>"

[sync]
max_bytes = 2147483648
max_entries = 200000
max_concurrent = 8
```

The token is read once at start, held in memory behind a type whose `Debug` is redacted, and never logged or
sent to a client. A token file readable by group or others is a start error. `sandcrab doctor --backend
vercel` checks the token (one list call), the project, and that every configured image exists.

Two keys are for tests against a fake provider and are not in the table above: `api_base` (`http://` is accepted
on loopback only) and `reconnect_budget_secs` (the 30 s of §6, shortened), which is refused unless `api_base`
is such a loopback `http://` address. It cannot be set against the real provider.

### 5.7 Timeouts, leaks, quotas

| Topic | Rule |
| --- | --- |
| Session limit | The provider stops a session at its `timeout` (default 5 min; at most 45 min on Hobby, 24 h on Pro and Enterprise). Create sends `timeout = ttl + 120 s`: Sandcrab's reaper destroys at the TTL with time left to sync out, and the provider is the backstop |
| No TTL | `ttl_secs: null` is refused on this backend (`POLICY_UNENFORCEABLE`): a session cannot be unbounded |
| `set_ttl` | `extend-timeout` by the difference. A provider refusal is returned as is |
| Leaks | Names are `sc-<server instance id>-<sandbox id>`; the instance id is 8 random bytes kept in the state directory. Tags: `sandcrab`, `sandcrab-instance`. At start the server lists by its prefix, then stops and deletes what a predecessor left (`reap_orphans(Owned)`), as on Docker. A server that never comes back leaks nothing past the session timeout |
| Create rate | The provider meters vCPUs allocated per minute (Pro: 150 at rest, rising to 5 000) and concurrent sandboxes (Hobby 10, Pro 10 000). `429` becomes `LIMIT_EXCEEDED` with the provider's retry hint; nothing queues, as in the server today |
| Delete rate | 20 per second per team. A token bucket at 15 per second in front of stop and delete; a mass destroy drains through it |
| Control plane | Five calls per sandbox lifetime (create, file write, prepare, stop, delete), one more with read-only mounts and one per TTL change, against 10 000 per minute on Pro. So about 1 600 full lifetimes per minute |
| Payment and plan errors | `402` and `403` become `UNAVAILABLE` with the provider's message; the server keeps running |
| Image not ready | `image_not_ready` on create becomes `TEMPLATE_ERROR` |

What the real API answered on 2026-12-02 (Hobby plan), which the rows above must be read with:

| Case | Answer |
| --- | --- |
| Invalid or missing token | `403`, never `401`: `{"error":{"code":"forbidden","invalidToken":true}}` or `"missingToken":true`. This is a credentials error (start error, `doctor`), not a plan error |
| Over a plan limit | `400 bad_request` with the plan in the message (`timeout` over 45 min at create), or `400 sandbox_timeout_invalid` (`extend-timeout` past the limit). No `402` was seen; map by `error.code` and keep `402` as a fallback |
| Rate limit headers | Every authenticated answer carries `x-ratelimit-limit`, `x-ratelimit-remaining` and `x-ratelimit-reset` (epoch seconds). Three buckets were seen: 1 000 per minute (reads, commands, files), 20 on create and 20 on delete, the last two with a reset a few seconds away. No `Retry-After` on any answer below `429` |
| `429` | Not recorded (R14): 30 no-op deletes at once did not trip the delete bucket. The provider's SDK reads `Retry-After` in seconds on `429` and gives up above 20 s; the backend does the same and falls back to `x-ratelimit-reset` |
| Name taken | `400 bad_request`; sandbox names are unique per project, including stopped ones |
| Image missing | `404 not_found`, "Image not found." `image_not_ready` was not reachable (R13) |
| Command on a stopped session | `410 sandbox_stopped` |
| Stop | Synchronous: answers `status: stopped` after about 1.5 s; a second stop is `200` again |
| Delete | `200` with the sandbox; a second delete is `404`. A delete of a running sandbox is accepted and the session is `404` at once, but nothing shows the VM stopped, so destroy keeps stop first |
| Stopped sandboxes | Stay listed (`status: stopped`) with their name taken until deleted: two from the first spike were still listed a day later. The explicit delete is required |
| List page size | `limit` above 50 is `400 bad_request` ("`limit` should be <= 50."), without rate limit headers. Found by `e2e-live` on 2026-12-03: the reaper asked for 100 |
| Image by digest | Create accepts `vercel/sandbox/universal@sha256:…` and reports the same digest (`e2e-live`, 2026-12-03). A pushed template image by bare name and digest, `sandcrab-base@sha256:…`, is reported team-scoped, `<team-slug>/<project>/sandcrab-base@sha256:…`, same digest (`template-image`, 2026-12-03) |
| Create time | Four creates of six took 0.9 s as the relay saw them, two took 2.0 and 2.1 s (no pattern found); the session's own `requestedAt` to `startedAt` is about 30 ms (`template-image`, 2026-12-03) |

## 6. Connection lifecycle

Reconnect lives in core, so it is tested without a provider and the next network backend gets it free. A
backend opts in through its handle; Docker, Firecracker and libkrun do not.

| Event | What happens |
| --- | --- |
| Control connection drops | Every call in flight fails with `ConnectionLost`: it may have run. Nothing is retried |
| Next call | Reconnect (connect, `auth`, `hello`) with backoff from 100 ms to 5 s, for at most 30 s. Calls wait for it. `hello` must report the same `crabd` start id (new field); a different one means the daemon restarted and the sandbox is torn down |
| Reconnect budget spent | The backend asks the provider for the session's status. Stopped: the sandbox is removed and `sandbox.destroyed` (`backend_exit`) is sent. Running but unreachable: calls fail with `UNAVAILABLE` (nothing ran) and the next call tries again |
| A process connection drops | `crabd` kills that process tree, as it does today when a client goes away. The stream ends with `CONNECTION_LOST`. No restart |
| A sync connection drops | That sync fails (§3.5) |
| Background processes (`process_start`) | Live in `crabd serve`, so they survive a control reconnect |

Secrets: the port URL and the token exist only in the server's memory, in types with a redacted `Debug`.
They are not in `SandboxInfo`, not in logs, not in errors, and no client ever sees them: clients reach a
sandbox through the server. A server restart forgets them, which matches the rule that a restart ends every
run (open question 5).

## 7. Network

| Sandcrab | Provider policy | Notes |
| --- | --- | --- |
| `disabled` (default) | `deny-all` | Blocks outbound traffic including DNS. The port URL still answers (spike) |
| `unrestricted` | `allow-all` | The cloud metadata address was unreachable in the spike; the e2e asserts link-local stays unreachable |
| `egress_restricted` + `allow_domains` | `custom` with `allowedDomains` | First backend to enforce it. The wildcard syntax matches (`*.example.com`, apex not included). Matching is by TLS SNI: plain HTTP is blocked, and domain fronting is possible where a CDN allows it. `network_policy_hint` says so |

The policy is part of the create call, so no sandbox ever runs with a wider policy than asked. Inbound stays
limited to the one declared port. The server API keeps its two modes for now (open question 4).

Verified 2026-12-02, each form set on a running session and probed from inside with `curl`:

| Request body | Stored as | Effect |
| --- | --- | --- |
| `{"mode":"deny-all"}` | `deny-all` | No DNS, no connection. (The port URL still answers: first spike) |
| `{"mode":"allow-all"}` | `allow-all` | HTTPS and plain HTTP work. `169.254.169.254` still does not connect |
| `{"mode":"allow-all","deniedCIDRs":[…]}` | refused | `400`: "Specific network restrictions can only be set in "custom" mode." |
| `{"allow":["*"],"subnets":{"deny":[…]}}` | `custom`, `allowedDomains: ["*"]`, `deniedCIDRs` | Everything but the denied ranges: this is "`allow-all` with denied CIDRs". Accepted in the create body too |
| `{"allow":["example.com","*.example.org"]}` | `custom`, `allowedDomains` | The named host over TLS only; plain HTTP to it is reset; other hosts fail in the TLS handshake |
| `{"subnets":{"deny":[…]}}` or `{}` | `custom` | Blocks everything, like `deny-all`: `custom` without `allow` allows nothing |

The legacy body `{"mode":"custom","deniedCIDRs":…}` was accepted as well; `mode`, `allowedDomains` and
`deniedCIDRs` are the shape every answer uses, whichever form was sent. The port URL answered WebSocket
upgrades under the `custom` policy of the fourth row for 39 minutes. Link-local was unreachable in every mode, so `unrestricted` stays plain `allow-all`; the
form with denied CIDRs is there if the e2e ever finds otherwise.

## 8. Security summary

| Boundary | Guard |
| --- | --- |
| Internet to `crabd` | 256-bit token per sandbox, constant-time check, pre-auth budget of 16 connections, 5 s handshake. `--ws` refuses to start without a token |
| Sandbox to host | Archives from the guest are hostile: `unpack_safe`, staging, limits. Nothing else flows back |
| Host to sandbox | The guest unpacks with the same rules beneath declared sync roots only |
| Provider credentials | Server only. Never in a sandbox, a client or a log |
| Client to server | Unchanged: peer uid, ownership per uid, mount roots |
| Read-only mounts | Sealed in the guest. A sandbox user with `sudo` could undo the seal; template images for this backend ship without it (risk R4). **Contradicted 2026-12-02:** the bootstrap command needs `sudo` in the image (§5.3), so the seal only holds if tools run as a user without it. Open until R4's fix is decided |

## 9. Scale

For thousands of sandboxes on one server:

- One WebSocket per sandbox for control, one per running process. The server already sizes its connection
  caps from `RLIMIT_NOFILE`; `max_sandboxes` (default 64) is the operator's to raise.
- One shared `reqwest` pool for the provider. No per-sandbox polling: status is asked only when a reconnect
  fails.
- Sync is bounded by `max_concurrent` and streams from disk. A spawn storm queues at the sync semaphore, not
  in memory.
- Create and delete limiters keep the server inside the provider's quotas (§5.7).
- Cost is the operator's: an idle 2 vCPU sandbox bills its 4 GB of memory for as long as it runs. Short TTLs
  matter more here than on a local backend.

## 10. Testing

| Layer | What | Runs |
| --- | --- | --- |
| Unit | `sandcrab-archive` (rule matrix both directions, ignore, limits), chunk framing, `Ws` adapter, REST types against recorded fixtures | Every push |
| Core with an in-process `crabd` | Sync in and out, conflicts, partial failure, reconnect through a proxy that cuts connections | Every push |
| Fake provider | A loopback HTTP server implementing §5.2. Its create starts an in-process `crabd` behind a real WebSocket and returns that URL. Faults: `429`, `402`, `5xx`, `image_not_ready`, slow create, dropped sockets, a session that stops | Every push |
| Server and TypeScript | Server API 1.1 and the SDK against a server on the fake provider | Every push |
| Live e2e | `cargo test -p sandcrab-backend-vercel --test vercel_e2e -- --ignored`, with credentials: spawn, tools, a process, sync both ways with a symlink attack from the guest, the three network modes, TTL extension, reap by prefix | `workflow_dispatch` only, in a GitHub environment that needs approval; at most 5 sandboxes, 10 min each, cleanup always runs |
| Soak | 200 sandboxes for 30 min, a 2 h idle connection, forced drops, quota errors, cost recorded | Once, by hand (`soak` step) |

CI on every push also builds the static `crabd` with `--ws` for both musl targets and records its size.

## 11. Risks, and the step that retires each

| # | Risk or gap in the spike | Retired by |
| --- | --- | --- |
| R1 | No reconnect was tested; the provider says WebSockets can close | `core-reconnect` (cut-connection proxy), `soak` (real drops) |
| R2 | No custom image: `crabd` was uploaded each time | **Retired 2026-12-03** by `template-image`: `templates/push-vercel.sh` pushed the `base` template with `crabd`, and the live suite passed in image mode (no upload of `crabd`; the bootstrap upload is under 1 KB) |
| R3 | Snapshots, drives and persistent sandboxes untested | Out of scope; create always sends `persistent: false` |
| R4 | Root without `sudo` in the image: does the provider's `sudo: true` work on an image that has no `sudo`? | **Answered 2026-12-02: no.** `sudo: true` runs the image's `sudo` as the provider's command user; without the binary it is `400 executable_not_found` (shown on a managed image with `sudo` moved away; a custom image was not booted, R13). So the image must keep `sudo` for that user, and that user can then undo a seal. Smallest fix, for `guest-sync` and `template-image` to settle: `crabd prepare` starts `crabd serve` as a second user that is not in `sudoers`, so tools and processes never run as the user that has `sudo` |
| R5 | Load: quotas, allocation ramp, cost | `soak` |
| R6 | WebSocket limits of the port proxy (idle time, lifetime, message size) are not documented | **Partly answered 2026-12-02** (§4): idle without pings is cut after 3 to 6 minutes, pings every 15 s hold, 32 MiB messages pass. The evidence ends at one Hobby session of 40 minutes; lifetime beyond that, and 2 h idle, need a paid plan: `soak` |
| R7 | Sync was a plain `tar` with no safe unpack and no limits | `archive-crate`, `guest-sync`, `core-sync`, attack cases in `e2e-live` |
| R8 | The port URL is public | Decision 7; reviewed in `review` |
| R9 | A long process dies on a network blip | Measured in `soak`. Follow-up: re-attachable processes |
| R10 | REST paths: `/v2` is documented, a `/v3` create exists | **Answered 2026-12-02** (§5.2): fixtures recorded; create at `/v3`, the rest at `/v2`, as the provider's SDK does. Paths live in one file |
| R11 | A server restart ends thousands of runs | Open question 5 |
| R12 | `crabd` grows with the WebSocket code | `guest-ws` size budget in CI |
| R13 | Registry push and custom image boot are unproven (found by `provider-contract`): the account token is not accepted by `docker login`, the path needs the team slug, and no custom image has been booted. Unknown with it: the command user of a custom image, `USER` and `WORKDIR`, time to `Ready`, the `image_not_ready` body | **Mostly retired 2026-12-03** by `template-image`, with Docker logged in by the provider's CLI (`vercel vcr login docker`, 12 h): path `vcr.vercel.com/<team-slug>/<project>/<name>`; create accepts the image by digest (bare name or team-scoped) and reports it team-scoped with the same digest; commands run as the image's `USER`, root without one (`USER 1000` gave uid 1000); `WORKDIR` is the session's cwd and `ENV` is applied; no `sudo` in the template images, so prepare and seal run without `sudo: true` (fixed). `base` showed `Preparing` 5 s after its push; creates 20 s and 4 s after a push were accepted. **Still open**: the `image_not_ready` body (never reached), and the CI route (OIDC exchange) for a push |
| R14 | No `429` and no `402` body was recorded; `Retry-After` on `429` is known only from the provider's SDK source | `vercel-client` treats both headers as optional and falls back to `x-ratelimit-reset`; `soak` records a real `429` |
| R15 | The command API's stream gives output only with `logs: true`, and a detached command's output only through a second call. A bootstrap command that fails silently would be invisible | `vercel-backend` sends `wait: true, logs: true` and puts the output in the error |

## 12. Provider facts

Checked against the provider's documentation on 2026-12-02.

| Fact | Value |
| --- | --- |
| Isolation | One Firecracker microVM per sandbox, own kernel; `sudo` available in managed images |
| Images | Any OCI image from the provider's registry, `linux/amd64`, digest references accepted; `ENTRYPOINT` and `CMD` are not run; at most 15 GB per image |
| Default image | `vercel/sandbox/universal:latest` (Ubuntu 26.04, commands as `ubuntu`, uid 1000, cwd `/vercel`) for a create at `/v3`. A create at `/v2` without `image` boots the legacy runtime instead (Amazon Linux 2023, `vercel-sandbox`, uid 1000, cwd `/vercel/sandbox`). Verified 2026-12-02 |
| Ports | At most 15 exposed per sandbox, each with a public URL |
| Resources | 1, or an even number of vCPUs: up to 4 (Hobby), 8 (Pro), 32 (Enterprise); 2 GB per vCPU; 64 GB disk |
| Session | Default timeout 5 min; maximum 45 min (Hobby), 24 h (Pro, Enterprise); extendable |
| Concurrency | 10 (Hobby), 10 000 (Pro, Enterprise) |
| Allocation rate | Hobby 20 to 40 vCPUs per minute; Pro and Enterprise 150 rising by 500 per minute to 5 000 |
| Control plane | 1 000 (Hobby), 10 000 (Pro), 100 000 (Enterprise) requests per minute; deletes 20 per second |
| Firewall | `allow-all`, `deny-all`, `custom` (domains by SNI, allowed and denied CIDRs); can change on a running session |
| Billing that touches the design | Traffic to and from exposed ports is billed data transfer; memory is billed while the sandbox runs |
| Tags | At most 5 per sandbox; list can filter by name prefix and tags |

What the documentation did not say, as settled by `provider-contract` on 2026-12-02 against the real API
(Hobby plan, region `iad1`, three sandboxes of 1 vCPU; scripts and numbers in `spikes/vercel-contract/`,
exchanges in `crates/sandcrab-backend-vercel/tests/fixtures/`). Each line is a verified fact with its date,
or a named risk of §11.

| Question | Answer |
| --- | --- |
| WebSocket idle timeout on port URLs | **Verified 2026-12-02.** Without any frame a connection is cut after 182 to 185 s from one client network and after 340 s from another, with no close frame. With a ping every 15 s (and every 60, 150, 170 s) it stays open. §4 |
| WebSocket maximum lifetime | **Risk R6.** Open for 39 min with pings, until the session ended; a Hobby session cannot be longer than 45 min, so nothing longer was measurable |
| WebSocket message size | **Verified 2026-12-02.** 32 MiB in one message passes unchanged; no limit found |
| WebSocket at session end | **Verified 2026-12-02.** TCP FIN without a close frame at the timeout; afterwards the port URL answers `502`, then `410`. §4 |
| Does `sudo: true` need `sudo` in the image | **Verified 2026-12-02: yes.** It executes the image's `sudo`; without it `400 executable_not_found`. R4 |
| Which user a custom image's commands run as | **Verified 2026-12-03.** The image's `USER`: root on the `base` template image (no `USER`), uid 1000 on the same image with `USER 1000:1000`; `WORKDIR` becomes the cwd of the session and of commands, `ENV` is applied. Managed images: uid 1000 (`ubuntu`; `vercel-sandbox` on the legacy runtime), with `sudo` without a password |
| File write: body size | **Verified 2026-12-02.** A 64 MiB `tar.gz` was accepted in 10 s; no limit found (the bootstrap upload is 2.6 MB with `crabd`) |
| File write: extraction | **Verified 2026-12-02.** GNU `tar` in the guest, into the existing directory named by `x-cwd` (the session's cwd when absent; `400` when it does not exist). File modes (`0600`, `0755`) and symlinks are kept; files end up owned by the command user. An entry with `..` is refused whole (`400`, `tar`'s stderr in `error.stderr`), as is a body that is not gzip |
| Error body for `429`, and `Retry-After` | **Risk R14.** Not recorded. Every answer carries `x-ratelimit-limit`, `-remaining`, `-reset`; `Retry-After` is read by the provider's SDK on `429` |
| Error body for `402` | **Risk R14.** Not reachable without spending. Plan limits that were reachable answer `400` (§5.7) |
| Error body for `image_not_ready` | **Risk R13.** Not reached: creates 20 s and 4 s after a push were accepted. The documentation names the code; a missing image is `404 not_found` |
| Error body in general, `403`, `404` | **Verified 2026-12-02.** `{"error":{"code","message",…}}`. Invalid or missing token is `403 forbidden` (`invalidToken` / `missingToken`), not `401`. Unknown session, sandbox or command is `404 not_found` |
| Does a stopped non-persistent sandbox leave metadata | **Verified 2026-12-02: yes.** It stays listed as `stopped` and keeps its name until deleted, for at least a day. After the delete, list and status no longer know it |
| `/v2` or `/v3` | **Verified 2026-12-02.** Create answers on both (and on `/v1`, `/v4`) with the same body; they differ in the default image. The provider's SDK 5.1.0 creates at `/v3` and calls everything else at `/v2`; the backend does the same. Which the provider keeps longest is its decision: paths stay in one file (R10) |
| `allow-all` with denied CIDRs | **Verified 2026-12-02.** Refused in that form (`400`); the same effect is `{"allow":["*"],"subnets":{"deny":[…]}}`, stored as `custom`, at create or on a running session. §7 |
| Push to the registry | **Verified 2026-12-03** with plain `docker push` after `vercel vcr login docker` (a 12 h token in Docker's credential store), to `vcr.vercel.com/<team-slug>/<project>/<name>`. Without the provider's CLI: **risk R13**, the account token is not accepted by `docker login` (`404`); the documented route is an OIDC token exchange from a CI provider, not tried |

## 13. Per flow step

Each step's acceptance and verification command are in the [flow](../plans/vercel-backend.flow.yaml).
Sections: `provider-contract` §11, §12; `archive-crate` §3.3, §3.4; `protocol-04` §3.2; `guest-ws` §4;
`core-reconnect` §6; `guest-sync` §3.2, §5.3; `core-sync` §3; `vercel-client` §5.1, §5.2, §5.6, §5.7;
`template-image` §5.5; `vercel-backend` §5, §7; `sdk-wiring` §3.6; `api-types-11`, `server-sync` and
`ts-sdk` §3.6; `e2e-live`, `ts-e2e` and `soak` §10.

## Decisions of the owner

Approved 2026-12-02; each answer is the recommended one.

1. **`multi_tenant_safe` on this backend: `true`.** The tenant boundary is the provider's microVM and
   Sandcrab adds no shared host. After the review this is stated in full in
   [hosting.md §6](../hosting.md#what-multi_tenant_safe--true-rests-on): the microVM boundary, deny-all
   egress at create, one 256-bit token per sandbox, and a host that treats everything from the port as
   hostile; and it holds for one server uid per tenant, which the server enforces for synced mounts.
2. **Synced ad-hoc mounts need an explicit `delivery: "synced"`.** A client that expects host edits to show
   up mid-run gets an error instead of a stale copy.
3. **A destroy whose sync-out fails keeps the sandbox until its TTL.** It holds the only copy of the work;
   `sync: "skip"` is there for a caller that does not care.
4. **`egress_restricted` stays out of the server API in this milestone.** The backend enforces it for the
   Rust SDK; the server API and the TypeScript SDK get it with the egress allowlist milestone.
5. **A server restart ends every cloud run.** Measured in the soak; re-adopting running sandboxes from a
   `0600` state file is a follow-up.
