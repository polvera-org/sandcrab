# AGENTS.md — Sandcrab Engineering & Handoff Guide

This file is the canonical instruction set for AI coding agents (Claude Code, Codex, Antigravity, Cursor, etc.) working in the **Sandcrab** repository.

Before planning or writing code, read:
1. [`BRIEF.md`](BRIEF.md) — product mission, research conclusions, and open decisions.
2. [`docs/ROADMAP.md`](docs/ROADMAP.md) — full phased implementation plan and tool catalog.

---

## 1. Non-Negotiable Architectural Invariants

1. **No Silent Security Downgrades**:
   - Every `RuntimeBackend` MUST explicitly report `BackendCapabilities` (`hardware_isolated`, `multi_tenant_safe`, `supports_snapshots`, `supports_host_dir_mounts`).
   - Never silently fall back from a hardware microVM backend (`Firecracker`, `CloudHypervisor`, `Libkrun`) to Docker. Docker is an officially supported backend (shared-kernel isolation, hardened; reports `hardware_isolated=false`, `multi_tenant_safe=false`) and must be selected explicitly.
   - The `crab` command line and `crab serve` use an explicit or saved backend first, then
     libkrun on Apple Silicon macOS or Docker elsewhere. They print the chosen backend and its capabilities at
     startup and stop if it is unavailable. The SDK, `sandcrab server` and `crab acp` still require an
     explicit backend (except ACP's opt-in `--host-sandbox`).
2. **One Guest Protocol Across All Backends**:
   - Host ↔ sandbox communication ALWAYS uses `sandcrab-protocol` talking to `crabd` (`sandcrab-guest`), whether over `virtio-vsock` (microVMs) or Unix socket/loopback (Docker).
   - Never bake Docker-specific `docker exec` shortcuts into `sandcrab-core` or `sandcrab-sdk`; all tools execute through `crabd` so local dev tests the real production protocol.
   - `crab` has exactly two narrow, explicit exceptions, listed with the crate in §2: MCP tools from the host, and
     `crab acp --host-sandbox` for a caller that already isolates the agent. Add no other.
3. **Native Rust Tools Inside `crabd`**:
   - File and search tools (`file_read`, `file_write`, `file_edit`, `file_delete`, `file_move`, `list_dir`, `glob`, `grep`) must be implemented natively in Rust inside `sandcrab-guest` (using crates like `ignore`, `globset`, `grep-searcher`, `similar`) rather than shelling out to `sed`/`grep`/`find`.
   - `bash` must enforce timeouts with full process-group cleanup (`killpg`) and bounded output truncation to protect LLM context windows.
4. **First-Class Persistent Workspaces**:
   - Ephemeral sandboxes and durable workspaces are separate lifecycles.
   - Workspaces must support host-side mutation between turns, multi-mount (`ReadWrite` / `ReadOnly`) on spawn, explicit `default_cwd`, and path-traversal/symlink safety.
5. **Pinned Templates (local integrity now, reproducible later)**:
   - Templates are standard OCI `Dockerfile`s + `sandcrab.toml` manifests.
   - Keep runtime versions modern (as of late 2026: Debian 13 `trixie-slim`, Python 3.15 + `uv`, Node.js 26 Active LTS).
   - Base images are digest-pinned in the repo (`FROM …@sha256:…`).
   - Built template images are pinned **host-locally** (`~/.sandcrab/template-pins/`, written by `templates/build.sh` or
     `sandcrab template pin`). That is local integrity ("unchanged since this host built it"), not provenance. Never
     commit host image IDs to `sandcrab.toml`, and never auto-trust an unpinned image. See
     [`docs/template-pins.md`](docs/template-pins.md).
   - microVM rootfs, kernel, libkrun libraries and `crabd` are pinned with SHA-256 digests.
   - Reproducible template content digests (pinnable in the repo, i.e. provenance) are a planned follow-up.
6. **Own Core Infrastructure**:
   - Do NOT pull in `kombuse-microvm` as a core dependency (see `BRIEF.md` §3). Keep `sandcrab-core`, `sandcrab-protocol`, and `sandcrab-guest` clean, owned, and modular.

---

## 2. Crate Map & Boundaries

| Crate | Role | Allowed Dependencies |
| :--- | :--- | :--- |
| `sandcrab-protocol` | Wire envelopes, `ToolCall`/`ToolResult`, JSON Schema export (`schemars`), protocol errors | Pure data/serde/schemars; **no** Docker, VMM, or Tokio runtime assumptions |
| `sandcrab-archive` | Workspace archives (`sandcrab-tar-v1`), shared by host and guest: the one packer (`pack_tree`, stat-only `scan_tree`, limits) and the one safe unpacker (`unpack_safe`: hostile input in both directions), ignore globs applied both ways, optional gzip, chunk framing with an end chunk. Blocking `std::io` only | `sandcrab-protocol` (format constants, and the one definition of the chunk framing and the ignore caps, re-exported), std, `tar`, `flate2`, `globset`, `rustix` (`fs`: `O_NOFOLLOW`). **No** Tokio, **no** other workspace crate, **no** `thiserror` |
| `sandcrab-guest` (`crabd`) | Static Linux binary running inside sandboxes; implements all agent tools, the connection verbs (`process.open`, forwards, `workspace.import` / `workspace.export` beneath `--sync-root` paths, unpacking only through `sandcrab-archive`), and the lifecycle commands `crabd init` (PID 1 of our microVMs) and `crabd prepare` / `crabd seal` (cloud sandboxes) | `sandcrab-protocol`, `sandcrab-archive`, async runtime, Rust FS/search/PTY crates; keep binary small & `musl`-compatible |
| `sandcrab-core` | `RuntimeBackend` trait, `Workspace` registry & mount model, `TemplateManifest`, `SandboxConfig`, `SandboxManager`; re-exports `sandcrab-archive` as `sandcrab_core::archive` | `sandcrab-protocol`, `sandcrab-archive`, core async/IO crates; **no** backend-specific crates (`bollard`, Firecracker, etc.) |
| `sandcrab-backend-docker` | Officially supported `RuntimeBackend` via hardened Docker containers (`bollard`) running real `crabd`; shared kernel, for single-tenant / trusted-host workloads | `sandcrab-core`, `sandcrab-protocol`, `bollard` |
| `sandcrab-rootfs` | Shared microVM rootfs pipeline (lib + `sandcrab-rootfs` bin): OCI image → `docker export` → augment (inject `crabd`, mountpoints) → rootless `mke2fs -d` → read-only ext4, content-addressed cache keyed by `sha256(image_id ‖ arch ‖ crabd_sha256 ‖ PIPELINE_VERSION)`, `--arch linux/amd64\|linux/arm64`, scratch drives, SHA-256 helpers, shared artifact `Error` | std, `tar`, `sha2`, `serde`/`serde_json`, `chrono`, `uuid`, `thiserror`; `clap`/`toml` for the bin. Drives the `docker` and `mke2fs`/`fakeroot` binaries. **No** VMM code, **no** Tokio, **no** `sandcrab-core` |
| `sandcrab-backend-firecracker` | Linux KVM `RuntimeBackend`: owned HTTP-over-UDS Firecracker API client, vsock `CONNECT` transport, pinned kernel/binary (`sandcrab-fc-fetch` bin), block-volume workspaces, tap pool; re-exports `sandcrab-rootfs` as `rootfs` | `sandcrab-core`, `sandcrab-protocol`, `sandcrab-rootfs`, Tokio, `rustix`, `tar`/`flate2`, `sha2`; drives the `firecracker`, `mke2fs`, `docker` and `curl` binaries. **No** Firecracker/VMM SDK crates, **no** `bollard` |
| `sandcrab-backend-libkrun` | macOS (Apple Silicon, Hypervisor.framework) + Linux KVM `RuntimeBackend` on libkrun: one signed `sandcrab-krun` helper process per sandbox (reads a validated `HelperConfig` from stdin, becomes the VMM, stdin lifeline), libkrun `dlopen`ed at runtime from SHA-256-pinned paths, ext4 block rootfs, live virtio-fs workspaces, TSI never implicit; `unrestricted` = pinned passt / gvproxy spawned by the helper behind its egress filter (`netstack.rs`); `entitlements.plist` + `scripts/sign-krun-helper.sh` | `sandcrab-core`, `sandcrab-protocol`, `sandcrab-rootfs`, Tokio, `rustix`, `sha2`, `nix` (`net`: `getifaddrs`), `libloading` (helper only). `unsafe_code = "deny"` with `src/ffi.rs` as the single `#[allow(unsafe_code)]` island. **No** link-time libkrun, bindgen or `krun-sys`, **no** `bollard`; builds and tests without libkrun installed |
| `sandcrab-backend-vercel` | Cloud `RuntimeBackend` on Vercel Sandbox (one provider microVM per sandbox; `hardware_isolated`, `multi_tenant_safe`, synced mounts only, never a fallback). `[vercel]` config and credentials (token from a `0600` file or `SANDCRAB_VERCEL_TOKEN`, redacted `Debug`, images pinned by digest), the owned REST client (provider paths only in `api.rs`), create and delete limiters, error mapping by `error.code`; spawn = create (network policy and `persistent: false` in the body) → upload token, prepare config and SHA-256-pinned `crabd` → `sudo crabd prepare` → `WsConnector` (`ws.rs`: hand-written upgrade, rustls with the `ring` provider, pings, redacted port URL) to `crabd serve --ws` → `crabd seal` for read-only mounts; session status probe for reconnects, provider timeout = TTL + 120 s (`VercelBackend::set_ttl`), stop then delete, orphan reaping by name prefix and instance tag (`reap.rs`). Fake provider on loopback HTTP with an in-process real `crabd` behind a real WebSocket (`testing`, `testing::guest`, feature `test-util`) | `sandcrab-core`, `sandcrab-protocol`, Tokio, `reqwest` (rustls), `tokio-tungstenite` (no `handshake` feature), `tokio-rustls` (`ring`), `webpki-roots`, `httparse`, `sha1_smol`, `futures-util`, `async-trait`, `serde`/`serde_json`, `thiserror`, `tracing`, `sha2`, `flate2`/`tar`, `getrandom`, `base64`; `sandcrab-guest` only behind `test-util`. **No** provider SDK crate, **no** `bollard`, **no** VMM code, **no** `aws-lc-rs`. Builds and tests without credentials and without network |
| `sandcrab-sdk` | Public ergonomic Rust SDK (`Sandcrab`, `Sandbox`, `WorkspaceClient`; explicit `.docker()` / `.firecracker()` / `.libkrun()` / `.vercel()`, never a fallback; `Sandbox::sync_out` and `destroy_with` for synced mounts; `set_ttl` is async and extends a vercel session before the TTL). `server_client`: a client of a running `sandcrab server`, without a backend | `sandcrab-core`, `sandcrab-protocol`; backends only behind feature flags (`docker` default; `firecracker` opt-in, Linux only; `libkrun` opt-in, macOS aarch64 + Linux, target-gated dependency; `vercel` opt-in, every target) |
| `sandcrab-server` | Host daemon behind `sandcrab server`: Unix-socket listener, peer-uid check (Tokio `peer_cred`), per-uid sandbox ownership and the sandbox user rule, JSON-RPC control connections, process and forward connections relaying records and bytes, allowed mount roots, limits sized from the fd limit, self-test as the peer, removal of a predecessor's sandboxes, graceful shutdown; on a backend that syncs (vercel): synced mounts under the mount roots and only for the server's own uid, `sandbox.sync`, destroy with sync, `backend_exit` with `mounts_lost`, the `[sync]` and `[vercel]` config tables, the TTL ceiling from the provider session limit. One explicitly chosen backend, never a fallback. Server API types and schema live in `sandcrab-protocol` (`api.rs`) | `sandcrab-sdk` (backends only via its features: default `docker`; `firecracker`, `libkrun`, `vercel` opt-in), Tokio, `rustix`, `serde`/`serde_json`, `toml`, `tracing`, `thiserror`, `uuid`, `chrono`, `getrandom`. **No** backend crate directly, **no** `bollard`, **no** `nix`, **no** HTTP stack, **no** TCP listener |
| `sandcrab-cli` (`sandcrab`) | Operator & developer CLI (`doctor`, `workspace`, `template`, `rootfs`, `libkrun install`, `run`, `tool`, `tools schema`, `server`, `selftest`; `--backend docker\|firecracker\|libkrun\|vercel`, `--libkrun-tsi`, `--vercel-config`) | `sandcrab-sdk` and `sandcrab-server` (backends via their features: default `docker`, `firecracker`, `libkrun`, `vercel`; `firecracker` and `libkrun` compile to nothing off their targets, since Cargo default features cannot be target-specific; `vercel` also turns on the server's feature, so `sandcrab server` serves `backend = "vercel"`), `clap`, `anyhow`, `tokio`, `toml` and `sha2` (the `[vercel]` file and the `crabd` pin check in `doctor`) |
| `sandcrab-agent` (binary `crab`, with a `sandcrab-agent` alias binary through 0.5.x; variables stay `SANDCRAB_AGENT_*`) | Coding agent whose sandbox tools are exactly the Sandcrab tools; also the Rust agent library: `AgentBuilder` embeds a session over six replaceable ports (`context`, `store`, `skills`, `engine`, `memory`, `knowledge`; memory and knowledge off unless a host or plugin binds them), with `sandbox(spawner)`, `executor_factory(...)` or `without_tools()` as the execution choice and `LlmClient` / `ToolExecutor` as the other boundaries ([as built](docs/design/agent-ports.md)). Model clients behind one `LlmClient` trait (`llm`: owned clients for the Anthropic Messages API, OpenAI Chat Completions and OpenAI Responses, with provider presets; no provider SDK). Two providers beyond keys: `opencode-go` (OpenCode Go subscription over Chat Completions: `x-opencode-session` on every request, live `/model` list and `/usage` meters from `llm::opencode_go`, `opencode` read as an alias) and `chatgpt` (crab's own Sign in with ChatGPT, `llm::siwc`: browser sign-in and registration with a one-time loopback listener, tokens in `<state root>/agent/chatgpt.json` mode 0600 with refresh and revoke, on the public OpenAI Responses API with plan-restricted requests; replaces the removed `codex` token reuse, which OpenAI's terms do not allow). `chatgpt` is never offered by `serve` (SIWC Terms §3.1: no general-purpose API access for other tools) and is refused under `acp --host-sandbox`. A session engine library (`engine`: one task per session owns the history and the sandbox; operations in, ordered events out; timing marks; no terminal code), the session store (`store`: an append-only journal of the exact API messages per session under `<state root>/agent/sessions/`), and three front ends on top of them: the `crab` CLI (REPL / one-shot, zero-config start on the current directory with the platform's default backend (libkrun on Apple Silicon macOS, Docker elsewhere; printed at start, never a fallback; #8), saved settings and keys (`settings`, `login`: `/login`, `/logout`, `/model`, `crab config`; mode 0600 under `<state root>/agent/`, used after flags and variables), `--rw` / `--ro` host mounts, `--resume` / `--continue`, `AGENTS.md` / `CLAUDE.md` of mounted host directories loaded into the first user message, `--timings`) `crab acp` (`acp`: an Agent Client Protocol server on stdin / stdout, one sandbox per session, permission requests, a hidden `reap-on-exit` process that removes a killed agent's Docker sandboxes), and `crab serve` (Responses API, model listing and session management over a private Unix socket or authenticated loopback TCP; follows the command-line backend rule). Like MCP tools, caller tools belong to the caller: the engine emits the call and the caller executes it and submits the result. An MCP client (`mcp`: streamable HTTP) for the tools a host gives a session. **Deliberate exception to invariant 2:** MCP tools run from the agent process on the host, not through `crabd`: they are the host's own tools, reached with the host's token, and a sandbox must not hold that token or need network for them. Every sandbox tool still goes through `crabd`, with one more exception: **second deliberate exception to invariant 2 (explicit opt-in, ACP only):** `crab acp --host-sandbox` (cargo feature `host-sandbox`, `acp::local`) runs the sandbox tools in the agent process with `sandcrab-guest`'s own tool code (`tools::dispatch`, `bash_cancellable`), no `crabd` and no sandbox, for a caller that already isolates `crab` (a container or sandbox of its own, where no backend can start). Isolation then comes entirely from that caller. The model key sits in the same process as the tools: kept out of the environment of `bash` and `process_start`, but readable through `/proc/<pid>/environ` by the same user, so callers hand it a proxy token, not a real key. `SANDCRAB_AGENT_ALLOWED_ROOTS` checks only the directories a session names; `bash`, `file_read` and `download` reach everything the agent's user can (`/proc/self/environ`, other inherited variables, keys saved under `<state root>/agent/`, the ChatGPT sign-in `chatgpt.json` included), so callers start it with no saved keys, no ChatGPT sign-in and only a proxy token in its environment. Never a default, never a fallback; refused with `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`, `--template`, `--network` and `--env`; a stderr notice on every start; not a flag of the interactive CLI, and `sandcrab-core`, `sandcrab-sdk` and `sandcrab server` gain no backend without a sandbox. `readOnlyDirectories` holds for the file tools only (not for `bash`) | `sandcrab-sdk` (backends via its features, like `sandcrab-cli`: default `docker`, `firecracker`, `libkrun`; the last two compile to nothing off their targets; `vercel` opt-in, passed through to the SDK, no `--backend vercel` yet), `sandcrab-guest` (feature `host-sandbox`, default on; its tool code only, never its server; builds alone with `--no-default-features --features host-sandbox`), `reqwest` (`rustls-tls`, `http2`; no default features), `rustix` (`fs`, `process`), `rustyline`, `clap`, `dotenvy`; never a backend crate directly |
| `sandcrab-bench` | Backend benchmark runner (scenarios, cgroup/`/proc` sampling, macOS helper RSS for libkrun, JSON results + schema); `sandcrab-bench agent`: `crab`'s context and resource baselines, driving the built binary (`acp --host-sandbox`) against a fake model and a fake MCP server on loopback ([`docs/bench/agent-baseline.md`](docs/bench/agent-baseline.md)) | `sandcrab-sdk` (`docker`, `firecracker`, `libkrun` features), `clap`, `schemars`; `bollard` (optional, `docker` feature) for resource sampling only; `tiktoken-rs` (local `o200k_base` token counts, no provider call). **No** runtime `sandcrab-agent` dependency: the agent is measured as a binary. A dev-dependency (`default-features = false`) only, for the context-budget test, which builds the session prefix with the agent's own code |
| `sandcrab-workflow` | Workflow engine, usable without a sandbox or an agent: a graph of steps read from YAML (`Workflow::from_yaml`), the step and run state machine, step types the host registers (`StepType`: `check`, `run`, `cancel`; `run` must be safe to call twice with the same `StepContext::key`), the built-in `condition` step, retry, cancel and recovery after a restart (`Engine`), and runs kept through `WorkflowStore` (`SqliteStore` with its own connection and two tables, `InMemoryStore`). Started by hand only. Guide: [`docs/workflows.md`](docs/workflows.md) | `serde`/`serde_json`, `serde_yaml`, Tokio (`rt`, `sync`), `async-trait`, `thiserror`, `tracing`, `uuid`, `chrono`; `rusqlite` 0.37 (`bundled`) behind the default feature `sqlite`, kept on the version Polvo links. **No** other workspace crate |

Outside the Cargo workspace: **`sdk/typescript`** (`@sandcrab/sdk`), the TypeScript client for `sandcrab server`. Node 26+, ESM,
no runtime dependency, no native code. Its wire types are generated from `sdk/typescript/schema/server-api.schema.json`, a byte copy
of the Rust snapshot `crates/sandcrab-protocol/tests/snapshots/server-api.schema.json` (`pnpm sync-schema && pnpm generate`; a unit
test fails when stale). Commands: `pnpm test`, `pnpm test:e2e` (needs `SANDCRAB_BIN`), `pnpm build`.

Future crates: the Python SDK (next milestone, on the same server API 1.1); `sandcrab-backend-cloud-hypervisor` (Phase 2 remainder, on hold).

---

## 3. Development & Verification Commands

```bash
# Check & build entire workspace
cargo check --workspace --all-targets

# Run unit tests (protocol, core, guest tool tests)
cargo test --workspace

# Run Docker end-to-end integration tests (requires Docker daemon)
cargo test --workspace -- --ignored

# Lint & formatting (must pass before committing)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Note on macOS local dev:
- `crabd` runs inside Linux containers/microVMs; cross-compile via `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl` (or build inside a multi-stage Docker template stage) while unit-testing `sandcrab-guest` tool modules natively on macOS.

### Benchmarks: smallest tier that answers the question

`sandcrab-bench` has three tiers (see [`docs/bench/README.md`](docs/bench/README.md#benchmark-tiers-pick-the-smallest-that-answers-the-question)):
**Smoke** (`--quick`, minutes, never published) is the default for revalidation; **Standard**
(`--resource-runs 10`, ~1 h) for step-level and perf before/after numbers; **Full** (canonical, hours) only
for published numbers and only when the human asks for it. Reuse earlier valid results when
the backend and host have not changed.

**Always preflight before Standard/Full:** `sandcrab-bench preflight --tier standard|full --backends ...` (about a
minute). `run` also preflights and refuses a run it predicts invalid; don't reach for `--force` to get past a busy
host or an exhausted density budget, fix the cause. Results record `tier` and `valid_for_tier`; `valid` still means
valid for Full (publishable).

### Disk hygiene (clean up after yourself)

This repo is heavy on disk: Rust `target/` dirs (several GB each), template images, rootfs images, and Docker
build cache. Dev machines can run out of space mid-task, which breaks Docker and every tool at once. So:

- **Check free space** (`df -h .`) before large builds, image builds or benchmarks, and again every so often in long
  tasks. If it drops below ~15 GB, clean up before you continue.
- **Share one build dir.** Parallel worktrees should not each build a full `target/`. Point them at a shared
  `CARGO_TARGET_DIR`, or delete a worktree's `target/` once its step is merged.
- **Remove what you created when you're done:** merged worktrees (`git worktree remove`), scratch rootfs/ext4 images,
  stopped test containers, and dangling images.
- **Prune Docker regularly:** `docker system df`, then `docker builder prune -f` and `docker image prune -f`. Only use
  `docker system prune -a` when no pinned template images are needed. Never remove volumes or images you didn't create
  without asking.
- **Clear tool caches when space is tight:** `cargo clean -p <crate>` for stale crates, `brew cleanup -s`,
  `npm cache clean --force`, `uv cache clean`.
- Never delete anything outside build output, caches and your own scratch files without asking the human.

---

## 4. Git & Commit Conventions

- Use **Conventional Commits** (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`) with optional crate scope (e.g., `feat(guest): implement file_edit tool with unified diff`).
- Keep commits **atomic**: one logical change per commit (docs, scaffold, single crate feature, single tool, etc.).
- Never commit secrets, `.sandcrab/` local state, or build artifacts.
- **Changelog: one file per pull request, never a line in `CHANGELOG.md`.** A notable change adds
  `changes/<issue>-<short-slug>.md` (format and allowed sections in [`changes/README.md`](changes/README.md));
  `CHANGELOG.md` holds released versions only and changes only at release
  (`node scripts/changelog.mjs release <version>`). Run `node scripts/changelog.mjs check` before pushing: it
  refuses a bad entry and any line added to `CHANGELOG.md` outside a release. `preview` prints the next release's
  notes; the script's tests are `node --test scripts/changelog.test.mjs`.

---

## 5. Picking Up From Here (Agent Handoff)

**Done.** Phase 1 (V1), the libkrun backend flow (Phase 2, partial), the server and SDK milestone and the first cloud
backend (flow `vercel-backend`, branch `feat/vercel-backend`) are complete; see
[`docs/ROADMAP.md`](docs/ROADMAP.md#status) and the flows
[`docs/plans/phase-1-mvp.flow.yaml`](docs/plans/phase-1-mvp.flow.yaml),
[`docs/plans/libkrun-backend.flow.yaml`](docs/plans/libkrun-backend.flow.yaml),
[`docs/plans/sdk-milestone.flow.yaml`](docs/plans/sdk-milestone.flow.yaml) and
[`docs/plans/vercel-backend.flow.yaml`](docs/plans/vercel-backend.flow.yaml). Four backends ship: Docker (Linux, and macOS
over the `tcp` transport), Firecracker (Linux KVM), libkrun (Apple Silicon macOS and Linux KVM) and Vercel Sandbox (cloud:
one provider microVM per sandbox, synced mounts, verified live in `crabd` upload mode and in image mode with the `base`
template). `sandcrab server` serves Docker,
libkrun and vercel to the TypeScript SDK over a Unix socket (**server API 1.1**, which still serves 1.0 clients;
**protocol 0.4** to `crabd`, which refuses a 0.3 peer, so host and `crabd` always come from one build); operator guide
[`docs/server.md`](docs/server.md), wire reference
[`docs/protocol.md`](docs/protocol.md#server-api-client--sandcrab-server), designs as built
[`docs/design/server-and-sdk.md`](docs/design/server-and-sdk.md) and
[`docs/design/cloud-backend-vercel.md`](docs/design/cloud-backend-vercel.md). Cloud backend: operator guide
[`docs/cloud-vercel.md`](docs/cloud-vercel.md), review [`docs/reviews/vercel-backend-review.md`](docs/reviews/vercel-backend-review.md),
the combined verification run and the not-verified list
[`docs/reviews/vercel-backend-results.md`](docs/reviews/vercel-backend-results.md). Host setup for every backend:
[`docs/hosting.md`](docs/hosting.md).

Release 0.5.2 adds the agent SDK: `sandcrab-agent` exposes `AgentBuilder`
over six ports (`context`, `store`, `skills`, `engine`, `memory`, `knowledge`) and three
execution choices (`sandbox(spawner)`, `executor_factory(...)`, `without_tools()`), with
memory and knowledge off by default. It is not on crates.io. The
as-built design is [`docs/design/agent-ports.md`](docs/design/agent-ports.md); application
guides are [`docs/embedding.md`](docs/embedding.md), [`docs/ownership.md`](docs/ownership.md),
[`docs/sessions.md`](docs/sessions.md) and [`docs/execution.md`](docs/execution.md).

Release 0.5.0 renames the coding agent's binary to `crab` (`sandcrab-agent` works through 0.5.x; `crabagent` and
`CRABAGENT_*` are gone; the crate, the package and `SANDCRAB_AGENT_*` keep their names), adds the `opencode-go` provider
(OpenCode Go subscription) and `chatgpt` (crab's own Sign in with ChatGPT, `crab login chatgpt`; never in `crab serve`,
refused under `acp --host-sandbox`), and removes `codex` token reuse. Release 0.4.0 renamed the agent to `sandcrab-agent` and added
`serve` with the Responses API, session management and event replay. The engine supports caller-owned tool
calls and lazy sandboxes with idle shutdown. The release also adds on-demand tools and skills, context-aware
tool result sizing, cache-preserving compaction and a fixed-prefix budget checked in CI.
See the [agent guide](docs/crab.md) and [release notes](CHANGELOG.md).

Known limits to keep in mind when touching the server: a program that kills its supervisor leaves its tree until the
sandbox is destroyed (`crabd serve` is not a subreaper, review M1); `backend_exit` is sent on vercel only (Docker and
libkrun do not notice a container or VM that died); libkrun x86_64 boots at most 4 mount devices; a server restart ends
every run; on vercel a synced mount is served only to the server's own uid (one server per user).

Known limits of the vercel backend: image mode is verified with the `base` template only (`templates/push-vercel.sh`;
a spawn takes 2.6 to 3.8 s there, 5.8 to 8.2 s in upload mode, both through a relay; the 2 s target without a relay is
not shown); memory is fixed at 2048 MiB per vCPU, so callers pass resources
(the templates' own are refused); no forwards, no published ports, no self-test; nothing was measured at scale (the
soak is deferred). The live e2e (`vercel_e2e`, `e2e-vercel.yml`) spends money and holds secrets: never run it on a
push, and never put a provider token, team id, project id or port URL in a fixture, a log or a commit.

**Next**, roughly in this order:
1. **Python SDK** on the same server API (1.1), mirroring the TypeScript SDK's outcomes and e2e.
2. **Vercel backend, to close the flow**: `e2e-live` again in image mode without a relay (spawn target 2 s), the first run of `e2e-vercel.yml` on
   GitHub (environment `vercel-e2e` and its secrets do not exist yet), and the `soak` on a paid plan (its minimal scope
   is in the flow step).
3. **The egress allowlist** and the secret-injection proxy (Phase 3); with it `egress_restricted` in the server API and
   the TypeScript SDK (the vercel backend already enforces it for the Rust SDK).
4. The vercel review backlog ([`docs/ROADMAP.md`](docs/ROADMAP.md#next): H1 long term (host I/O as the client's uid and a
   walk by descriptor, with L4), the rest of M1 (a real case-insensitive filesystem, Unicode variants), M2 on the
   provider (live checks of the seal), L2 (drop guard around create, reap while running), L1 / R13 on a custom image).
5. The server and SDK review backlog (M1 subreaper in `crabd serve`, m3 `tree_kill` reported without evidence, m4
   ownership race, m5 more protected mount roots, m6 cross-uid e2e, m9 self-test sandboxes not counted) and the open
   items of the live reports (`unrestricted` and macOS Docker `tcp` through the server, `backend_exit` on Docker and
   libkrun, log level, doctor noise).
6. The libkrun review backlog: R18, N2, N3 (`integrity-fixes`), R10 (sign and notarize with a real Developer ID; note
   that `sandcrab libkrun install` re-signs every helper), the `doctor` checks for swap and TSI precedence, I1, R9.
   Also drop the stale "e2e pending" note from the libkrun `doctor` summary.
7. Benchmarks ([`docs/bench/README.md`](docs/bench/README.md#open-bench-todo)): Docker vs libkrun on mac-m2 in an idle
   weekend window; one valid, interleaved `docker,firecracker,libkrun` run on an SSD/NVMe KVM host. Then regenerate
   `docs/site/bench-report.html` (`scripts/bench-report-data.py`).
8. The older deferred review items: pack/commit workspaces through the verified root fd and have `crabd` re-check root
   dev/ino after start; the cross-registry nesting race.
9. Phase 2 remainder: Cloud Hypervisor backend, Firecracker `jailer` (then reconsider `multi_tenant_safe`), libkrun helper
   confinement (Seatbelt / Landlock + seccomp), reproducible template content digests.
