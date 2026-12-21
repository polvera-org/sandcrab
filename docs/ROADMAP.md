# Sandcrab — Phased Implementation Roadmap

This document captures the detailed technical blueprint for executing Sandcrab across four phases so any engineer or AI agent can pick up and plan individual phases cleanly.

---

## Status

State at 2026-12-18: the latest release is **0.5.1** (2026-12-17); this tree is the unreleased
**0.5.2** line. Phase 1 (V1) is done, Phase 2 is partly done (the
libkrun backend, plus the Firecracker backend validated on real KVM), the server and
TypeScript SDK milestone, pulled ahead from Phase 3, is done, the first cloud backend
(Vercel Sandbox, issue #3) is built and verified live in upload and image mode, and
`crab` (the coding agent; `sandcrab-agent` in 0.4.x and `crabagent` before) has several model providers,
an ACP mode and MCP tools. On the 0.5.2 line `sandcrab-agent` also exposes the public
`AgentBuilder` and six session ports ([below](#agent-sdk-builder-and-six-ports-branch-only-052-line)).
Execution flows:
[`plans/phase-1-mvp.flow.yaml`](plans/phase-1-mvp.flow.yaml),
[`plans/libkrun-backend.flow.yaml`](plans/libkrun-backend.flow.yaml),
[`plans/sdk-milestone.flow.yaml`](plans/sdk-milestone.flow.yaml) and
[`plans/vercel-backend.flow.yaml`](plans/vercel-backend.flow.yaml). Decisions:
[ADR 0001](decisions/0001-phase-1-decisions.md), [ADR 0002](decisions/0002-server-and-sdk.md),
[design/libkrun-backend.md](design/libkrun-backend.md), [design/server-and-sdk.md](design/server-and-sdk.md),
[design/cloud-backend-vercel.md](design/cloud-backend-vercel.md).

### V1 (Phase 1): done

- `sandcrab-protocol`: u32 big-endian length-prefixed JSON-RPC 2.0 (16 MiB max frame),
  typed params/results, error codes, JSON Schema export. Reference: [protocol.md](protocol.md).
- `crabd`: all Tier 1 tools, `process_start/poll/stdin/kill/list`, `upload`/`download`
  (single file, base64), `--unix` / `--tcp` / `--vsock`, PID 1 `init` mode for microVMs.
- `sandcrab-core`: `WorkspaceRegistry` (managed and host-dir workspaces, cross-process
  leases, traversal/symlink guards, overlap refusal), `TemplateRegistry` with pins,
  `SandboxManager` with TTL reaper and lifecycle timings.
- `sandcrab-backend-docker`: hardened Docker backend, officially supported for
  single-tenant / trusted-host workloads (selected explicitly with `--backend docker`; never a
  fallback; reports `hardware_isolated = false`, `multi_tenant_safe = false`).
- `sandcrab-backend-firecracker`: owned API client, pinned kernel/binary, vsock, block-volume
  workspaces with sync-back, tap pool + nftables networking.
- `sandcrab-sdk`, `sandcrab` CLI ([cli.md](cli.md)), `crab` coding agent
  ([crab.md](crab.md); crate `sandcrab-agent`), `sandcrab-bench`.
- Templates `base`, `python-dev`, `ts-dev` (with `python3`), `render`, `general`.
- Verification: QA + security review (3 rounds, PASS), live crab run (then `crabagent`)
  ([bench/live-check.md](bench/live-check.md)) and its fixes, Docker benchmark
  ([site/bench-report.html](site/bench-report.html)).

### libkrun backend flow (Phase 2, partial): done

Final review verdict: **ship with follow-ups** (no critical, high or open medium findings;
[reviews/libkrun-backend-review.md](reviews/libkrun-backend-review.md)).

- **libkrun backend** (`sandcrab-backend-libkrun`) on Apple Silicon macOS (Hypervisor.framework)
  and Linux x86_64 KVM: one signed `sandcrab-krun` helper per sandbox as the VMM, libkrun
  loaded at runtime from SHA-256-pinned paths, ext4 block rootfs, **live virtio-fs workspaces**
  with fd-pinned share roots, published ports over vsock tunnels, TSI never implicit,
  `unrestricted` network through a pinned userspace netstack (gvproxy on macOS, passt on Linux)
  behind the helper's default-deny egress filter, cgroup v2 leaves on Linux.
  `sandcrab libkrun install`, `doctor` `lk:*` checks, crab `--backend libkrun`. Reports
  `hardware_isolated = true`, `multi_tenant_safe = false`.
- **`sandcrab-rootfs`**: the OCI → ext4 pipeline extracted from Firecracker and made
  arch-aware (amd64 and arm64 templates).
- **Firecracker on real KVM**: the KVM e2e suite and the SDK e2e suite pass on a bare-metal
  host; published ports over vsock tunnels; SMTP and reserved ranges blocked in
  `fc-net-setup.sh`; first Docker-vs-Firecracker benchmark.
- **Docker on macOS**: a loopback `tcp` transport through a hardened relay container on an
  ICC-off bridge, for Docker Desktop.
- **Protocol 0.2**: per-sandbox 256-bit token on every `crabd` connection, with a pre-auth
  queue that keeps unauthenticated peers out of connection slots.
- **Guest hardening** in microVMs: Docker-parity capabilities, `no_new_privs`, pids cap and
  `/tmp`, then hardening sysctls and read-only `/proc/sys` and `/sys`; fails closed
  ([design/guest-seccomp.md](design/guest-seccomp.md)). A guest seccomp profile was evaluated
  and deferred.
- **Pins verified through the fd that is used**: stat-stamped `0444` rootfs images (libkrun
  and Firecracker), fd-loaded libkrun/libkrunfw, fd-executed netstack and helper on Linux,
  helper install record ([design §12.4](design/libkrun-backend.md)).
- **Host-local template pins** ([template-pins.md](template-pins.md)): local integrity, not
  provenance.
- **Benchmarks** on three hosts (dev-vps, kvm-dedicated, mac-m2) with a per-host report;
  all runs are indicative (none is marked valid).

### Server and SDK milestone: done

Results per host, and what was not verified: [reviews/sdk-milestone-results.md](reviews/sdk-milestone-results.md).
Review: [reviews/sdk-milestone-review.md](reviews/sdk-milestone-review.md).

- **`sandcrab server`** (`sandcrab-server`): one explicitly chosen backend (Docker or libkrun),
  a Unix socket with a peer-uid check, sandboxes owned per uid, a sandbox user rule, labels and
  TTLs, allowed mount roots with host folders at the same path, limits sized from the fd limit,
  notifications, graceful shutdown, removal of a predecessor's sandboxes. A systemd unit for
  Linux; on macOS a child of the client with `--lifeline-stdin`. Guide: [server.md](server.md).
- **Server API 1.0**: control, process and forward connections, records end to end, a JSON Schema
  snapshot from which the SDK generates its types ([protocol.md](protocol.md#server-api-client--sandcrab-server)).
- **Protocol 0.3** between host and `crabd`: `process.open` with a supervisor per process that
  kills the whole tree, exact env and argv, per-process limits; forwards announced by `crabd`,
  never dialled by it; `fs.identity`.
- **TypeScript SDK** (`sdk/typescript`, `@sandcrab/sdk`): spawn, bounded exec with five
  outcomes, mounts, forwards to a TCP port, a Unix socket or an in-process handler, events,
  capabilities and a self-test that runs as the caller. A fake server for unit tests.
- **Self-test**: 15 named lines per template, a pass only on a specific refusal.
- **Bring-your-own-image templates** (`external = true`), pinned like built ones.
- Verified: 1037 Rust tests; TS unit 64/64; TS e2e 52 pass, 2 skipped on Docker and libkrun
  (Linux KVM and Apple Silicon); live on `dev-vps` (root systemd service, client in a container)
  and `mac-m2` (server as a child); the adopter's conformance suite through a pilot adapter on
  both backends. Targets (forward 50 MB/s, warm Docker exec p50 30 ms) met on every host.

### Cloud backend on Vercel Sandbox: done in upload and image mode, two steps open

Guide: [cloud-vercel.md](cloud-vercel.md). Design with its as-built table:
[design/cloud-backend-vercel.md](design/cloud-backend-vercel.md#as-built-what-changed-against-this-design).
Review: [reviews/vercel-backend-review.md](reviews/vercel-backend-review.md). Every suite that
ran on the integrated branch, and what was not verified:
[reviews/vercel-backend-results.md](reviews/vercel-backend-results.md).

- **`sandcrab-backend-vercel`**: one provider microVM per sandbox, driven by an owned REST
  client; the same `crabd` protocol over a WebSocket on the sandbox's public port, guarded by a
  256-bit token per sandbox; egress denied in the create call; `egress_restricted` enforced by
  the provider's domain allowlist (Rust SDK only); orphans reaped by name prefix. Reports
  `hardware_isolated = true` and `multi_tenant_safe = true`
  ([what that rests on](hosting.md#what-multi_tenant_safe--true-rests-on)). Never a fallback.
- **Workspace sync as a core concept**: a host folder is copied in at spawn and copied back on
  demand and at destroy, by two native `crabd` verbs. One shared crate, `sandcrab-archive`,
  packs and unpacks on both sides and treats both directions as hostile. Conflicts are
  detected, ignored paths and git's control files are never written on the host.
- **Protocol 0.4** between host and `crabd`: `workspace.import`, `workspace.export`, the
  feature `workspace.sync`, a start id in `hello`; `crabd serve --ws`, `crabd prepare` and
  `crabd seal`. A 0.4 host refuses a 0.3 `crabd`.
- **A control connection that reconnects** (opt-in per backend, vercel only): calls in flight
  fail with `CONNECTION_LOST` and are never sent again; a dead sandbox becomes `backend_exit`.
- **Server API 1.1** (serves 1.0 clients): `delivery: "synced"` and `ignore` on a mount,
  `sandbox.sync`, `sync` on destroy, `mounts_live` / `mounts_synced`, `SYNC_FAILED`,
  `CONNECTION_LOST`, `mounts_lost`. The TypeScript SDK follows.
- **Verified**: fmt, clippy and the unit tests of the workspace; the fake-provider suites of
  the backend, the SDK, the server and the TypeScript SDK; the live e2e against real sandboxes
  (upload mode, Hobby plan), green on three runs with nothing left at the provider, the last
  on the integrated branch together with the Docker, Firecracker and libkrun e2e suites; warm
  tool call p50 17 to 22 ms.
- **Image mode** (flow step `template-image`, done 2026-12-03): `templates/push-vercel.sh`
  pushes a pinned template image with `crabd` to the provider's registry; the live suite
  passed on the `base` image (spawn 2.6 to 3.8 s through a relay, against 5.8 to 8.2 s in
  upload mode).
- **Open** (flow steps not done): `e2e-live` (the 2 s spawn target is not shown: about 1.9 s
  is estimated without the relay, no such run was made; and the manual workflow has never run
  on GitHub), and
  `soak` (deferred: it needs a paid plan; nothing is measured at scale).

### Coding agent (`crab`): done

Guide: [crab.md](crab.md). Provider design and terms research:
[design/agent-providers.md](design/agent-providers.md). QA and security review:
[reviews/agent-harness-review.md](reviews/agent-harness-review.md).

- **Model providers** through owned clients behind one `LlmClient` boundary: Anthropic
  Messages, OpenAI Chat Completions (OpenRouter, SubQ, OpenCode Go and any compatible server) and the
  OpenAI Responses API (`openai`, and `chatgpt`: your ChatGPT plan through crab's own Sign in with
  ChatGPT, a preview, not available in `crab serve`).
- **Rename and providers (0.5.0, epic "molting", #140 to #142):** the agent is `crab` (`sandcrab-agent`
  stays an alias binary through 0.5.x, `crabagent` and the `CRABAGENT_*` variables are gone, the crate and
  the `SANDCRAB_AGENT_*` variables keep their names); the `opencode` preset (Console, pay as you go) became
  `opencode-go` (the Go subscription, with a live `/model` list and `/usage`); provider `chatgpt` replaced
  `codex`, which reused the Codex CLI's token against OpenAI's terms and is removed.
- **Session engine** (operations in, ordered events out), a per-session journal written every
  step, `--resume` / `--continue`, project instruction files from mounted host directories.
- **`crab acp`**: an Agent Client Protocol server on stdio, bounded exit, an orphan
  watcher for a killed agent's Docker sandboxes; MCP tools from the host over streamable HTTP
  (run on the host, not through `crabd`: a documented exception to invariant 2).
- **Cancellation reaches the sandbox** (`bash` through `crabd`'s process API), context window
  management with automatic compaction, per-prompt limits.

### Agent SDK: builder and six ports (branch-only, 0.5.2 line)

Not in v0.5.1 and not in a published crate: this is the unreleased 0.5.2 line
(`epic/sandcrab-molting`), recorded by `changes/151-agent-runtime-ports.md`. The as-built
design is [design/agent-ports.md](design/agent-ports.md); the original intent is
[agent-ports.md](agent-ports.md). Guides: [embedding](embedding.md), [ownership](ownership.md),
[sessions](sessions.md), [execution](execution.md).

- **`AgentBuilder`** is the public Rust entry: `AgentBuilder::new(Arc<dyn LlmClient>)`, then
  `.build()` (which opens nothing), then `agent.start(SessionOptions::new())` or
  `agent.resume(id, options.authorize_resume(id))`. A session gets its own engine state,
  executor, journal writer and context; shared clients are `Arc`s and factories run once
  per session.
- **Six ports** replace the native pieces: `context` (`ContextProvider`), `store`
  (`SessionStore`), `skills` (`SkillSource`), `engine` (`AgentEngine`), `memory`
  (`MemoryProvider`) and `knowledge` (`KnowledgeProvider`). Memory and knowledge are
  disabled by default and bound by a host or plugin; both are scoped reads, not automatic
  cross-session recall. Sessions are unsaved until a store is supplied.
- **Three execution choices**: `sandbox(spawner)` (a lazy SDK executor with the built-in
  tool catalog), `executor_factory(...)` (trusted application code once per session) and
  `without_tools()` (caller tools and extension reads stay available). `engine::start_with`
  stays internal; a custom engine uses `TurnCx::step`.
- Tests: `crates/sandcrab-agent/tests/builder.rs`, `builder_engine.rs`,
  `builder_extensions.rs` and `host_mode.rs`.

### Next

Next milestone candidates, in order:

1. **Python SDK** on the same server API (1.1).
2. **Close the vercel flow**: `e2e-live` in image mode without a relay (from a host that may
   hold the token, near `iad1`),
   the first run of `e2e-vercel.yml`, and the minimal soak described in the flow step.
3. **The egress allowlist** and the secret-injection proxy (Phase 3), so `egress_restricted` and
   `secrets` stop being refused on the local backends, and `egress_restricted` reaches the
   server API and the TypeScript SDK.
4. **Open items from the milestone's reports**: the review backlog below; `unrestricted` network
   and the macOS Docker `tcp` transport through the server end to end; a `sandbox.destroyed` with
   reason `backend_exit`; the default log level hides refused connections and sandbox events (F8);
   `doctor --server-config` runs every backend's checks (F9); `doctor --backend libkrun` exits 1
   for unbuilt templates it does not need; a libkrun systemd unit on Linux. (The libkrun netstack
   e2e did run on `kvm-dedicated` on 2026-12-03, with a libkrun rebuilt from the pinned source with
   its `net` feature: [reviews/vercel-backend-results.md](reviews/vercel-backend-results.md#rust).)

In progress (flow step `integrity-fixes`): the top three items of the review backlog below
(R18, N2, N3).

Review backlog, in priority order ([reviews/libkrun-backend-review.md](reviews/libkrun-backend-review.md#consolidated-follow-up-backlog)):

1. **R18:** check (or tighten) the state root, `bin/` and `artifacts/` modes at backend
   construction, so a pre-existing group-writable tree cannot hold a replaced helper.
2. **N2:** bind each stat stamp to the digest it was recorded with.
3. **N3:** clear the netstack's quarantine attribute through the verified fd, at install too;
   fix the hints.
4. **R10:** sign and notarize with a real Developer ID (ad-hoc + hardened runtime is verified).
   `sandcrab libkrun install` re-signs every helper it installs, so a pre-signed helper cannot
   be distributed yet.
5. `doctor` checks for `memory.swap.max` (R7) and TSI-vs-netstack precedence (R12).
6. **I1:** pass the verified root drive fd into the Firecracker child before the jailer lands.
7. **R9:** clear setuid/setgid on virtio-fs shares, or refuse group-/world-accessible share
   roots.
8. **N1** (optional): pre-auth eviction grace period and counters.
9. **I2, I3, I5:** helper-pin reload on mismatch, the legacy-manifest chmod fallback,
   duplicate relay networks on Docker < 25.
10. fs-verity fast path (optional).
11. Docs only: R13 (DNS via the host resolver), R15 (uplink snapshot), R17 (tool processes
    share `crabd serve`'s uid).

Server and SDK milestone review backlog ([reviews/sdk-milestone-review.md](reviews/sdk-milestone-review.md)):

- **M1:** `crabd serve` as a subreaper that kills what a dead supervisor leaves (today:
  `tree_clean: false`, the client destroys the sandbox; stated in [server.md](server.md)).
- **m2:** two codes named `LIMIT_EXCEEDED` (server -32104, guest -32011).
- **m3:** `server.capabilities` says `tree_kill: "subreaper"` with no live sandbox or self-test
  behind it; report `"unknown"` until there is evidence.
- **m4:** `destroy_by_label` can answer `empty: true` while a create of that uid is between
  spawn and `set_owner`.
- **m5:** refuse `/`, `/run`, `/var/run` as mount roots; protect the Docker socket's directory;
  catch a protected directory bind-mounted below a requested mount.
- **m6:** a Linux e2e for the cross-uid guarantee (a second uid on the build host).
- **m7:** sleeps used as synchronisation in server and TS unit tests.
- **m8:** one run of the server under the systemd unit before the pilot. (Done on `dev-vps` in
  `live-linux`; the hardening options were not tested one by one.)
- **m9:** self-test sandboxes are not counted against `max_sandboxes`.
- Nits: process ids share one namespace across uids; `server.hello` does not advertise
  `max_disk_mb`; `sandbox.destroyed` can be sent twice in a race.

Vercel backend review backlog ([reviews/vercel-backend-review.md](reviews/vercel-backend-review.md#status-after-review-fixes)),
what `review-fixes` left open:

- **H1, long term:** one server for several uids on a backend that syncs. Today a synced
  mount is served only to the server's own user. It needs the host I/O done as the client's
  uid (a helper per client, or `setfsuid` on a dedicated thread) **and** the pack, the
  fingerprint and the mirror walked by descriptor (`openat` with `O_NOFOLLOW` at every
  level, `openat2(RESOLVE_BENEATH)` on Linux, as `fsx.rs` does for single files), so that a
  client cannot swap a directory for a symlink between the check and the use. Not done in
  `review-fixes`: it rewrites two walkers in two crates (`pack_tree`, `mirror`) plus
  `remove_dir_all` and the cross-filesystem copy by descriptor, and with one uid on both
  sides the race is against oneself. **L4** (the dir-mode pass of `unpack_safe`, the
  `set_permissions` of the mirror) goes with it.
- **M1, rest:** run the mirror's alias tests on a real case-insensitive filesystem (the
  macOS job); refuse the creation of a Unicode-normalisation variant of a non-ASCII ignored
  name (today only an existing host entry is detected); report kept git control files in
  the sync result instead of a log line (an API field); decide whether the Firecracker
  drive copy and the swap of a managed directory get the git guard too.
- **M2, rest:** add to the live e2e what was shown off the provider only: `crabd serve` has
  `/` as cwd and no descriptor in a sealed root, a write through `/proc/<pid>/cwd` fails,
  and a read-only mount two levels into a read-write one is refused at spawn.
- **L2:** a drop guard around the provider create that removes by name; treat a 5xx answer
  to a create like a lost one; a reap by prefix while the server runs, which must know the
  creates in flight so that it does not remove one.
- **L1 / R13:** verify on a custom image that the default sandbox user has no `sudo`.
- **Not in the review, found since:** the shipped templates' own resources are refused on
  vercel (memory is 2048 MiB per vCPU), so every caller passes resources: decide between a
  per-backend default and a clearer hint; `[vercel] default_vcpu` is read and validated but
  never used, and is the natural place for that default (with memory following from it).
  `crab` has no `--backend vercel`. The self-test
  cannot run on vercel (it needs forwards). The risks the soak would have retired are open:
  R1 (real drops), R5 (quotas, cost), R6 (a connection older than 40 minutes), R9 (a long
  process and a network blip), R14 (a real `429` body).

Also next:

- Benchmarks: Docker on mac-m2 (`--backends docker,libkrun`) in an idle weekend window; one
  interleaved, valid `docker,firecracker,libkrun` run on an SSD/NVMe KVM host (kvm-dedicated's
  HDDs skew Docker); rerun Firecracker with its memory/CPU probes ([bench/README.md](bench/README.md#open-bench-todo)).
- Reproducible template content digests, so pins can be committed as provenance
  ([template-pins.md](template-pins.md#follow-up-reproducible-template-digests)).
- Older review items: two registries with different `SANDCRAB_HOME` can nest workspace
  roots; the Docker bind and the Firecracker pack resolve the workspace path after
  verification (fix: pack/commit through the verified root fd, and a `crabd` dev/ino check
  after start).

### Later

- **Phase 2 remainder (on hold):** the focus is Docker and libkrun. Cloud Hypervisor backend; Firecracker `jailer` confinement (until
  then `multi_tenant_safe = false`) and snapshots; libkrun helper confinement (Seatbelt on
  macOS, Landlock + seccomp + per-sandbox uid on Linux); `tar.zst` transfers,
  `stream_event` output streaming; Tier 3 browser tools.
- **Phase 3:** the egress allowlist and secret-injection proxy (`egress_restricted` and
  `secrets` are refused at spawn time until then, except `egress_restricted` on vercel through
  the Rust SDK). `sandcrab-server` and the TypeScript SDK were
  pulled forward and are done; the Python SDK is next (see Phase 3).

---

## Tool Catalog (Target Agent Interface)

Every tool exports a JSON Schema via `schemars` so LLM tool-calling (Anthropic, OpenAI, Gemini) binds directly to `sandcrab-protocol`.

### Tier 1 — Core Computer-Use Tools (Phase 1 MVP)
| Tool | Capabilities |
| :--- | :--- |
| `bash` | Run shell commands with `cwd` (defaults to sandbox `default_cwd`), `env`, `timeout_ms`, full process-group cleanup (`killpg`), and bounded head+tail output truncation. |
| `file_read` | Read file contents with 1-based `offset` and `limit`, line numbers, and safe binary-file detection. |
| `file_write` | Create/overwrite files with auto-created parent directories, optional `append`, and atomic write-via-rename. |
| `file_edit` | Exact-match search-and-replace (`old_string` -> `new_string`, optional `replace_all`), failing cleanly if missing or ambiguous, returning a compact unified diff. |
| `file_delete` | Delete file or directory (`recursive: true` required for directories). |
| `file_move` | Move/rename files or directories inside the sandbox. |
| `list_dir` | Directory listing with entry type, size, permissions, optional `depth`, and `.gitignore` support. |
| `glob` | Fast pattern matching via Rust `ignore` + `globset` crates (respects `.gitignore`). |
| `grep` | High-speed regex/literal content search via `ripgrep` core crates (`grep-searcher` + `grep-regex` + `ignore`), returning file, line, match, and optional context lines. |

### Tier 2 — Process, Transfer & Lifecycle Tools (Phase 1–2)
| Tool | Capabilities |
| :--- | :--- |
| `process_start` / `process_poll` / `process_stdin` / `process_kill` | Manage long-running background or interactive PTY processes (dev servers, REPLs, watchers). |
| `upload` / `download` | Stream files or `tar.zst` archives between host and sandbox. |
| `expose_port` | Expose an internal TCP port via local forward (dev) or signed ephemeral preview URL (server/cloud). |
| `sandbox_snapshot` / `sandbox_fork` | *(Orchestrator/SDK)* Checkpoint sandbox disk + memory state and branch parallel agent attempts. |

### Tier 3 — Template-Gated Visual / Browser Tools (Phase 2–3)
| Tool | Capabilities |
| :--- | :--- |
| `browser_navigate` / `browser_screenshot` / `browser_eval` | Headless Chromium/Playwright automation enabled on `render` template. |
| `desktop_action` *(future)* | Optional Xvfb + pointer/keyboard/screenshot primitives for GUI agents. |

---

## Phase 1 — Foundation & Working Local MVP

**Goal**: End-to-end working Rust SDK, CLI, guest daemon (`crabd`), persistent Workspaces, and curated templates running locally via `DockerBackend` (with the exact same `crabd` wire protocol used by future microVM backends).

### Deliverables
1. **`sandcrab-protocol`**:
   - Framed RPC envelope (length-prefixed JSON-RPC 2.0 recommended; confirm with user before locking).
   - Full `ToolCall`, `ToolResult`, `StreamEvent`, `ProtocolError`, and `tool_definitions()` JSON Schema export.
   - Serialization round-trip and JSON Schema snapshot unit tests.
2. **`sandcrab-guest` (`crabd`)**:
   - Async Tokio server accepting `--unix <path>`, `--tcp <addr>`, and (Linux) `--vsock <port>`.
   - Complete Tier 1 tools + `process_*` + `upload`/`download`.
   - Native unit tests covering timeouts/`killpg`, binary detection, ambiguous `file_edit`, `.gitignore` handling in `glob`/`grep`, and PTY/process cleanup.
3. **`sandcrab-core`**:
   - `WorkspaceRegistry`: `create`, `register_host_dir`, `list`, `put_file`, `read_file`, `delete_file`, `remove` with canonical path-traversal guards.
   - `TemplateRegistry`: load & validate `sandcrab.toml` manifests and SHA-256 artifact pins.
   - `SandboxManager`: orchestrate `RuntimeBackend`, resolve mounts & `default_cwd`, enforce TTL timeouts, proxy typed tool calls to `crabd`.
4. **`sandcrab-backend-docker`**:
   - `bollard`-based dev backend explicitly marked `hardware_isolated = false, multi_tenant_safe = false`.
   - Hardened container defaults (`--cap-drop=ALL`, memory/CPU/PIDs limits, configurable network mode).
   - Multi-workspace bind mounts (`rw`/`ro`), `crabd` binary startup, UDS/TCP client transport.
5. **`sandcrab-sdk` & `sandcrab-cli`**:
   - Ergonomic Rust API (`Sandcrab`, `Sandbox`, `WorkspaceClient`).
   - CLI commands: `sandcrab doctor`, `sandcrab workspace ...`, `sandcrab template list|build`, `sandcrab run`.
6. **Curated Templates**:
   - Working Docker builds for `base` (Debian 13 `trixie-slim`), `python-dev` (Python 3.15 + `uv`), `ts-dev` (Node.js 26 Active LTS + `pnpm`/`bun`), and `render` (Chromium + Playwright + `ffmpeg` + `imagemagick` + `typst`).

### Verification Gate
- `cargo test --workspace` passes (protocol, core, guest tools).
- `cargo test --workspace -- --ignored` passes end-to-end against real Docker containers + `crabd` + persistent workspace mutation between turns.
- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass cleanly.

---

## Phase 2 — Production MicroVM Isolation

**Goal**: True hardware-virtualized isolation with zero shared kernel on Linux servers and macOS developer laptops.

### Deliverables
1. **OCI → MicroVM RootFS Pipeline (`sandcrab-templates` / `sandcrab-core`)**: **done** (`sandcrab-rootfs`, arch-aware, stamped cache).
   - Convert OCI image layers into ext4 rootfs images with `crabd` injected as init/service and SHA-256 manifest pinning.
2. **`sandcrab-backend-libkrun`**: **done** (see [Status](#libkrun-backend-flow-phase-2-partial-done)).
   - Native hardware-isolated microVMs on Apple Silicon macOS (Hypervisor.framework) and Linux (KVM) with `virtio-fs` workspace mounts and `virtio-vsock` to `crabd`.
3. **Linux Production MicroVM Backend(s)** *(order decided by Open Decision #4 in `BRIEF.md`)*:
   - **`sandcrab-backend-firecracker`** (built and passing on real KVM; `jailer` and snapshots pending): Owned HTTP-over-UDS Firecracker client, `jailer` confinement (chroot, cgroups v2, seccomp), `virtio-vsock` to `crabd`, `virtio-blk` persistent ext4/`dm-thin` workspaces, and **memory + disk snapshot/restore** (<50ms warm starts).
   - **`sandcrab-backend-cloud-hypervisor`**: Linux KVM with native `virtio-fs` (`virtiofsd`) host-folder workspace mounts, snapshots, and future GPU/hotplug support.

---

## Phase 3 — Self-Hostable Control Plane, Multi-Language SDKs & B2B Security

**Goal**: Turn Sandcrab into a deployable self-hosted platform consumable from any language or agent framework.

### Deliverables
1. **`sandcrab-server`**: *done in the server and SDK milestone, differently from this plan:* JSON-RPC over a Unix socket with a peer-uid check, no HTTP, no API key, no TCP listener ([ADR 0002](decisions/0002-server-and-sdk.md)). A remote listener, workspace endpoints and a preview-URL proxy remain open.
2. **Egress & Secret-Injection Proxy**: Per-sandbox domain allowlists plus host-side HTTP proxy that injects API credentials on outbound requests so secrets never exist inside sandbox memory/env.
3. **TypeScript & Python SDKs**: first-class clients so existing TypeScript and Python agent products can
   replace their homegrown sandbox managers with Sandcrab. The TypeScript SDK is done (over the server API);
   the Python SDK is next, on the same API.

An MCP server is no longer planned: tools are consumed through the SDKs, the CLI and the exported JSON Schemas.

---

## Phase 4 — Managed B2B Cloud Tier & Template Marketplace

**Goal**: Horizontal multi-node fleet orchestration and commercial ecosystem.

### Deliverables
1. Multi-node placement scheduler, tenant isolation, usage metering, and quotas.
2. Remote snapshot storage with `userfaultfd` lazy memory paging across nodes.
3. Signed **Template Registry & Marketplace** (public curated templates + private org templates with vulnerability scanning and SHA-256 provenance).
