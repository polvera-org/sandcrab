# Execution

Execution is Sandcrab's second layer: a sandbox and its tools, without Crab's agent loop. This
page maps every interface that can run code in a Sandcrab sandbox to its protocol, its
configuration and the backend it can use, and it states the trust boundary of each path. Crab
itself is described in [crab.md](crab.md); the sandbox daemon is [server.md](server.md).

Until the crates are published, build from this checkout. No Sandcrab crate is on crates.io
yet, so `cargo add sandcrab-sdk` is unverifiable until publication.

**Start without the agent.** Three execution-only routes, in order of least setup:

```sh
# 1. The sandbox CLI, one command in one sandbox.
cargo build --release -p sandcrab-cli
target/release/sandcrab doctor
target/release/sandcrab --backend docker run -t base -- 'uname -a'

# 2. A server for many sandboxes, then a client (TypeScript shown in sdk/typescript).
target/release/sandcrab server --config server.toml   # socket and backend in the file
```

```rust
// 3. The Rust sandbox SDK, in your own application.
use sandcrab_sdk::{DockerConfig, SandboxConfig, Sandcrab};

let sandcrab = Sandcrab::builder().docker(DockerConfig::default()).build()?;
let sandbox = sandcrab.spawn(SandboxConfig::from_template("base")).await?;
let out = sandbox.bash("uname -a").await?;
println!("{}", out.stdout);
sandbox.destroy().await?;
```

The `sandcrab` CLI requires `--backend` for every command that starts a sandbox; the `crab`
command has a platform default (below). Every route names its backend once and keeps it:
Sandcrab never falls back to another one.

## Choose an interface

Eight interfaces run or reach execution. The wire is the same in every sandbox: the host and
`crabd` speak **protocol 0.4** over the backend's transport ([protocol.md](protocol.md)), and
a client of `sandcrab server` speaks **server API 1.1** ([protocol.md](protocol.md#server-api-client--sandcrab-server)).

| Interface | What it runs | Wire / protocol | Configuration path | Backend choice | Evidence · guide |
| --- | --- | --- | --- | --- | --- |
| **Rust agent** (`sandcrab-agent`, `AgentBuilder`) | Your application embeds the session engine. Executor tools run only with `sandbox(spawner)` or `executor_factory(...)`; `without_tools()` keeps caller tools and provider reads. | In-process Rust API. `sandbox(spawner)` reaches `crabd` through `sandcrab-sdk` (protocol 0.4); MCP is the host's streamable-HTTP client. | `AgentBuilder` methods and `SessionOptions`; the library takes explicit values. The `crab` front end adds `SANDCRAB_HOME`, `SANDCRAB_BACKEND`, provider variables and `<state root>/agent/settings.json`. | Explicit: the spawner names its backend; a custom executor's isolation is application-defined; `without_tools()` has no sandbox. | [builder.rs](../crates/sandcrab-agent/src/builder.rs) · [as-built design](design/agent-ports.md) · [crab.md](crab.md) |
| **Rust sandbox SDK** (`sandcrab-sdk`) | One sandbox per `Sandcrab::spawn`, driven by `Sandbox` / `WorkspaceClient`. | `sandcrab-protocol` 0.4 to `crabd` over the backend transport (Unix socket, TCP relay, vsock or WebSocket). | Code: `Sandcrab::builder().state_dir(..).docker(..)` / `.firecracker(..)` / `.libkrun(..)` / `.vercel(..)`, `.mount_policy(..)`. Environment: `SANDCRAB_HOME`, `SANDCRAB_CRABD`, `SANDCRAB_DOCKER_TRANSPORT`, `SANDCRAB_LIBKRUN_CGROUP`, `SANDCRAB_VERCEL_TOKEN`. | Explicit and required: no default backend, no fallback. | [lib.rs](../crates/sandcrab-sdk/src/lib.rs) · [hosting.md](hosting.md) · [cli.md](cli.md) |
| **Sandbox CLI** (`sandcrab`) | Operator and developer commands: `run`, `tool`, `tools schema`, `doctor`, `workspace`, `template`, `rootfs`, `libkrun install`, `server`, `selftest`. | SDK to `crabd` (0.4); its `server` subcommand starts the daemon (server API 1.1 to clients). | `--backend` / `SANDCRAB_BACKEND`, `--state-dir` / `SANDCRAB_HOME`, `--templates-dir`, `--crabd`, `--vercel-config`, `SANDCRAB_DOCKER_TRANSPORT`. | **Explicit only.** No backend selected is an error naming the compiled ones. | [main.rs](../crates/sandcrab-cli/src/main.rs) · [cli.md](cli.md) · [hosting.md](hosting.md) |
| **Sandbox server** (`sandcrab server`) | A host daemon that owns one backend and serves many clients over a Unix socket. Sandboxes outlive a client connection. | Server API 1.1 to clients; protocol 0.4 to `crabd`. No TCP listener, no token: peer uid. | `--config FILE` (TOML: `socket`, `backend`, `mount_roots`, `[limits]`, `[sync]`, `[vercel]`) and flags that override it; `SANDCRAB_HOME`, `SANDCRAB_CRABD`. | **Explicit only**: `backend` in the config or `--backend`. The server never picks one. | [lib.rs](../crates/sandcrab-server/src/lib.rs) · [server.md](server.md) |
| **TypeScript client** (`@sandcrab/sdk`) | A client of `sandcrab server`: sandboxes, processes, mounts, forwards, events, self-test. It starts no sandbox itself. | Server API 1.1 over a Unix socket; it also works with 1.0 servers. | `connect({ socketPath, reconnect? })`; `createSandbox`, `spawn`, `exec`, `sync`, `destroy`. | None of its own: it inherits the server's backend and asks `server.capabilities`. | [README](../sdk/typescript/README.md) · [sdk-typescript.md](sdk-typescript.md) · [server.md](server.md) |
| **Rust client** (`sandcrab_sdk::server_client`) | A client of `sandcrab server`: create, list and destroy sandboxes, and processes with their streams. No mounts sync, forwards, events or self-test. It starts no sandbox itself. | Server API 1.1 over a Unix socket. | `ServerClient::new(socket)`. | None of its own: it uses the server's backend. | [server_client.rs](../crates/sandcrab-sdk/src/server_client.rs) · [server.md](server.md) |
| **ACP** (`crab acp`) | The agent as an Agent Client Protocol server on stdio, one sandbox per session, or no sandbox with `--host-sandbox`. | ACP version 1: newline-delimited JSON-RPC 2.0 on stdin/stdout. Tools via `crabd` 0.4, or in-process with `--host-sandbox`; MCP from the host over streamable HTTP. | Flags before `acp` plus the process environment only (no `.env` file); `SANDCRAB_BACKEND`, `SANDCRAB_CRABD`, `SANDCRAB_AGENT_*`. No saved settings. | **Explicit only** (`--backend` / `SANDCRAB_BACKEND`), or `--host-sandbox` (no backend). Docker and libkrun mount session directories; Firecracker cannot. | [host.rs](../crates/sandcrab-agent/src/acp/host.rs) · [crab.md](crab.md#acp-mode) · [host-sandbox](crab.md#host-sandbox-mode---host-sandbox) |
| **Responses service** (`crab serve`) | The agent behind an OpenAI Responses API HTTP server; one process, many sessions, a lazy sandbox per session. | Responses API over HTTP (Unix socket, or loopback TCP with a bearer token); tools via `crabd` 0.4; the request's function tools become caller tools. | `--socket` / `--listen`, `--bearer-token(-file)`, `--allowed-roots`, backend and provider flags; `SANDCRAB_AGENT_SERVE_*`, `SANDCRAB_HOME`. | Flag / `SANDCRAB_BACKEND`, then the saved default, then the platform default (below); a request cannot choose one. | [runtime.rs](../crates/sandcrab-agent/src/serve/runtime.rs) · [crab.md](crab.md#serve-mode) |

### Who chooses the backend

Only two commands have a platform default, and neither falls back after it is chosen:

| Entry point | Rule |
| --- | --- |
| `crab` (interactive or one-shot), `crab serve` | `--backend` / `SANDCRAB_BACKEND`, then the saved `crab config set backend` default, then the platform default: **libkrun on Apple Silicon macOS, Docker elsewhere**. The choice and its reason are printed at start; a backend that is not ready ends the run with exit code 1. |
| `crab acp` | Explicit `--backend` / `SANDCRAB_BACKEND` only, or `--host-sandbox`. Saved settings are not read. |
| `sandcrab`, `sandcrab server` | Explicit only (`--backend`, `SANDCRAB_BACKEND`, or a server config's `backend`). |
| Rust agent library, Rust sandbox SDK | Explicit in code: an execution choice and a backend (`.docker()`, `.firecracker()`, `.libkrun()`, `.vercel()`). |
| TypeScript client, Rust client | No choice: it uses the backend of the server it connects to. |

The platform default is a convenience of the `crab` command line, not an API default. A
library caller gets `MissingExecution` from `AgentBuilder`, or
`SandboxError::InvalidConfig` from the sandbox SDK, not a guessed backend.

## Backends

Four backends ship. They run the same templates, the same static `crabd` and the same
protocol; they differ in what isolates the sandbox and in what host they need. Every backend
declares its [`BackendCapabilities`](../crates/sandcrab-core/src/backend.rs), and the manager
refuses a request a backend does not declare instead of dropping it. `supports_host_dir_mounts`
means **live** sharing; `supports_sync` means mounts copied through `crabd`.

### Where each backend runs and how it is chosen

| Backend | Host targets | Build features | How it is selected | Declared isolation | Evidence · setup |
| --- | --- | --- | --- | --- | --- |
| **Docker** | Linux x86_64/aarch64 with Docker Engine (tested on Debian/Ubuntu VPS); macOS with Docker Desktop, which uses the `tcp` transport. Rootless Docker is untested. | `docker`: default of `sandcrab-sdk`, `sandcrab-server`, `sandcrab-cli` and `sandcrab-agent`. | `--backend docker` / `SANDCRAB_BACKEND=docker`; `.docker(DockerConfig)`; `backend = "docker"` in a server config. `docker-dev` is accepted as an alias. | Shared host kernel, hardened: `hardware_isolated = false`, `multi_tenant_safe = false`. | [capabilities](../crates/sandcrab-backend-docker/src/backend.rs) · [Linux setup](hosting.md#1-docker-host-linux) · [macOS](hosting.md#23-docker-on-macos-docker-desktop) |
| **Firecracker** | Linux x86_64 with `/dev/kvm` (bare metal, or a VM with nested virtualization). | `firecracker`: default of `sandcrab-cli` and `sandcrab-agent`, opt-in in `sandcrab-sdk` and `sandcrab-server`; compiles only on Linux. | `--backend firecracker` (alias `fc`) / `SANDCRAB_BACKEND`; `.firecracker(FirecrackerConfig)`; a server config may name it, but it is not served: no forwards, mounts or process options. | Own guest kernel: `hardware_isolated = true`, `multi_tenant_safe = false` until `jailer` confinement. | [capabilities](../crates/sandcrab-backend-firecracker/src/backend.rs) · [setup](hosting.md#33-firecracker) |
| **libkrun** | macOS on Apple Silicon (Hypervisor.framework); Linux x86_64 with KVM. | `libkrun`: default of `sandcrab-cli` and `sandcrab-agent`, opt-in in `sandcrab-sdk` and `sandcrab-server`; compiles only on macOS aarch64 and Linux. | `--backend libkrun` (alias `krun`) / `SANDCRAB_BACKEND`; `.libkrun(LibkrunConfig)`; `backend = "libkrun"` in a server config. | Own guest kernel: `hardware_isolated = true`, `multi_tenant_safe = false` (the device model runs as the host user). | [capabilities](../crates/sandcrab-backend-libkrun/src/backend.rs) · [macOS setup](hosting.md#22-libkrun-on-macos) · [Linux](hosting.md#34-libkrun-on-linux) |
| **Vercel** | Any host that reaches the provider: no Docker, no KVM. Region `iad1` by default. | `vercel`: default in `sandcrab-cli`; opt-in in `sandcrab-sdk`, `sandcrab-server` and `sandcrab-agent` (the agent has no `--backend vercel`). | `--backend vercel` plus `--vercel-config` (or `SANDCRAB_VERCEL_CONFIG`, `<state root>/vercel.toml`); `.vercel(VercelConfig)`; `backend = "vercel"` with a `[vercel]` table in a server config. | Provider microVM: `hardware_isolated = true`, `multi_tenant_safe = true` for one server uid per tenant. | [capabilities](../crates/sandcrab-backend-vercel/src/backend.rs) · [setup](hosting.md#6-vercel-sandbox-cloud-backend) · [operator guide](cloud-vercel.md) |

### Mounts, network and ports

| Backend | Mount model | Network limits | Ports, forwards, self-test | Evidence · setup |
| --- | --- | --- | --- | --- |
| **Docker** | Live bind mounts (`supports_host_dir_mounts = true`), host mounts served, no sync. `disk_mb` is not enforced (overlay2 needs a quota-capable filesystem). Mount `(dev, ino)` is checked on Linux only (Docker Desktop shares files through a VM). | `disabled` or `unrestricted`. `unrestricted` is Docker's default bridge with no egress filter: link-local `169.254.0.0/16` is blocked (and Docker Desktop's `host.docker.internal` is unreachable), LAN and private ranges are reachable, IPv4 only. `egress_restricted` is refused. | Published ports bind `127.0.0.1`; forwards yes. | [backend.rs](../crates/sandcrab-backend-docker/src/backend.rs) · [hosting.md](hosting.md#1-docker-host-linux) |
| **Firecracker** | Block drives: workspaces are copied in at spawn and synced back at destroy. No live share, no on-demand sync through `crabd`, no host mounts. | `disabled` or `unrestricted` (tap pool plus the nftables policy: private, metadata and reserved ranges and SMTP blocked unless opted in). `egress_restricted` is refused. | `--port` works through a vsock tunnel; server forwards are refused. | [backend.rs](../crates/sandcrab-backend-firecracker/src/backend.rs) · [hosting.md](hosting.md#33-firecracker) |
| **libkrun** | Live virtio-fs shares (`supports_host_dir_mounts = true`) and block volumes; host mounts served; no sync. At most 4 mount devices on Linux x86_64 (16 cap elsewhere). | `disabled` or `unrestricted` through the pinned userspace netstack, behind a default-deny egress filter. TSI is a deprecated opt-in. `egress_restricted` is refused. | `--port` through a vsock tunnel; forwards yes. | [backend.rs](../crates/sandcrab-backend-libkrun/src/backend.rs) · [hosting.md](hosting.md#2-macos-apple-silicon) |
| **Vercel** | Synced only (`supports_sync = true`): copied in at spawn, copied back on demand and at destroy. A `ro` mount is sealed and never copied back. No live mount. | `disabled`, `unrestricted`, or `egress_restricted` with a provider domain allowlist through the **Rust SDK only**; the server API offers the first two. Egress is denied in the create call. | No forwards and no published ports; the self-test cannot run (it needs forwards). | [backend.rs](../crates/sandcrab-backend-vercel/src/backend.rs) · [cloud-vercel.md](cloud-vercel.md) |

A template's network policy is never rewritten. `egress_restricted` in a template is refused
by Docker, Firecracker and libkrun until the Phase 3 proxy exists, and the error says so.

### What has been tested

| Backend | Tested | Unverified |
| --- | --- | --- |
| **Docker** | The Docker backend on Linux (`dev-vps`, `kvm-dedicated`) and on macOS Docker Desktop (backend tests, `tcp` relay); `sandcrab server` with the TypeScript e2e on Linux. [Results](reviews/sdk-milestone-results.md) · [setup](hosting.md#1-docker-host-linux) | Docker on macOS through the server; `unrestricted` network through the server end to end; rootless Docker; the cross-uid e2e (it needs a second local user); `disk_mb` enforcement. |
| **Firecracker** | Real-KVM e2e (6/6 on a bare-metal host), SDK e2e, benchmarks. [Hosting](hosting.md#33-firecracker) | `sandcrab server` (not served: it refuses forwards, mounts and the server's process options); `jailer` confinement; snapshots. |
| **libkrun** | VM suite on `mac-m2` and `kvm-dedicated`; `sandcrab server` as a client child on macOS and as an ordinary user's process on Linux; TypeScript e2e (52 pass, 2 skipped); 64 directory mounts on Apple Silicon, 4 on x86_64. [Results](reviews/sdk-milestone-results.md) · [setup](hosting.md#22-libkrun-on-macos) | A libkrun server under a systemd unit (it was not tested); Developer ID signing and notarization with a real certificate; helper confinement (Seatbelt/Landlock). |
| **Vercel** | Live e2e in upload mode (three green runs, Hobby plan) and in image mode with the `base` template only; `sandcrab server` plus the TypeScript SDK on a stand-in provider; the fake-provider suites. [Guide](cloud-vercel.md) · [results](reviews/vercel-backend-results.md) | Paid plans; the soak (scale, long sessions, real drops, cost); the 2 s spawn target without a relay; the other templates as images; the seal against a determined sandbox user; `token_file` live; a real `429`/`402`; `e2e-vercel.yml` on GitHub. |

"Unverified" means built but not shown to work in that combination; it is not a promise. The
full not-verified lists are in [vercel-backend-results.md](reviews/vercel-backend-results.md)
and [sdk-milestone-results.md](reviews/sdk-milestone-results.md).

## Trust boundaries

### The sandbox is the isolation boundary

`crabd` has no path jail: its file and search tools reach anything the `crabd serve` uid can
reach inside the sandbox ([protocol.md](protocol.md#tools), path policy). The isolation
boundary is the container or microVM; host-side workspace guards (path traversal, symlinks)
live in `sandcrab-core`.

- **Docker is a shared kernel.** It is hardened (capabilities dropped, no new privileges,
  private IPC, PID/memory/CPU limits, a `nosuid,nodev,noexec` `/tmp`, a per-sandbox token) and
  officially supported, but it is not a hardware boundary and not safe for mutually
  untrusted tenants. Use it for your own agents and trusted code.
- **Firecracker and libkrun give a guest kernel**, but neither reports `multi_tenant_safe`:
  libkrun's device model runs as the host user without Seatbelt or Landlock, and Firecracker
  waits for `jailer` confinement.
- **Vercel's `multi_tenant_safe = true`** rests on the provider's microVM boundary, egress
  denied at create, one 256-bit token per sandbox and a host that treats the sandbox as
  hostile; it is a statement about one server uid per tenant, not several uids behind one
  server ([hosting.md](hosting.md#what-multi_tenant_safe--true-rests-on)).
- **A live mount writes as you.** Guest writes land on the host as the host user, and a guest
  `chmod u+s` reaches the host file (setuid to `<user>`). On a multi-user host keep workspace
  roots and registered host directories at `0700` ([hosting.md](hosting.md#44-workspaces-and-multi-user-hosts)).
- **Read-only has limits.** A `ro` mount is enforced by the backend (for example Docker's
  bind, libkrun's host-side server, `crabd seal` on Vercel), but anything running as the same
  user outside that mount is not constrained by it.

### Tools that do not run in the sandbox

- **Host MCP tools.** MCP servers are the host's own tools, reached from the agent process
  over streamable HTTP, never through `crabd`. Their token is sent only to that server, and
  the MCP client never uses a proxy. Results, errors and tool descriptions that quote a header
  are scrubbed before the model or client sees them. The sandbox needs no network for them,
  and never holds their token ([crab.md](crab.md#mcp-servers)).
- **Caller tools.** They belong to the caller: the engine emits the call and the caller
  executes it and submits the result. In `crab serve`, the request's function tools become
  caller tools, so the HTTP client runs them, not the sandbox.
- **Injected executors.** `executor_factory` hands your factory the session's
  `ExecutorOptions` and expects a `ToolExecutor` back. It is trusted application code:
  whatever isolation it provides is the application's decision. The hidden `--fake-executor`
  flag of ACP and serve substitutes a fake executor for tests; it is not a user feature.

### The ACP host-sandbox exception

`crab acp --host-sandbox` runs the tools in the agent process, through `sandcrab-guest`'s own
tool code: no `crabd`, no sandbox, no backend. **Isolation comes entirely from the caller**
(a container, a per-run user, another sandbox). Its limits are part of the contract:

- The model key is in the same process as the tools. It is stripped from the environment of
  `bash` and `process_start` programs, but a program of the same user can read it in
  `/proc/<pid>/environ`. Hand this process scoped proxy tokens, never a real key.
- Every other inherited variable (MCP tokens, cloud credentials) reaches `bash` and
  `process_start`. Saved keys under `<state root>/agent/` and the ChatGPT sign-in
  `chatgpt.json` are readable by the same user through `file_read` or `bash`, so start it
  with none of them in its state root.
- `readOnlyDirectories` is enforced for the file tools that change something, not for `bash`
  or `process_start` programs.
- `session/cancel` kills the process group; a descendant that left it with `setsid` survives.
  A `crab` killed with `SIGKILL` stops nothing.
- It refuses `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`, `--template`, `--network`
  and `--env`, prints a notice on every start, and is not a flag of the interactive CLI
  ([crab.md](crab.md#host-sandbox-mode---host-sandbox)).

### What is never silently downgraded

The backend is chosen once and kept. A request that cannot be honoured fails with a named
error; it is never turned into something weaker:

- **Backend.** A backend that is not ready is an error (`crab` exits 1 with the reason).
  `require_hardware_isolation` refuses a shared-kernel backend instead of accepting it.
- **Network.** A policy a backend cannot enforce is `PolicyUnenforceable`; a template's
  `egress_restricted` is never rewritten to another policy.
- **Mount delivery.** A `live` mount is never turned into a copy, nor the reverse. Vercel
  refuses a live mount; a live backend refuses a synced one.
- **Options.** Forwards, host mounts, `/tmp` options and process limits are refused by name
  when the backend does not declare them ([`RequestedOptions::check`](../crates/sandcrab-core/src/backend.rs)).
- **Secrets.** Refused until Phase 3 on every backend.
- **Versions and pins.** Host and `crabd` refuse another protocol version; server and client
  refuse another API version; an unpinned or mismatched template image is refused.
- **Accounting.** Docker's `nproc` counts the whole host uid (`nproc_scope = host_uid`), which
  the capability reports; use `pids_max` to bound a sandbox.

### Tokens and credentials

- **The model key stays on the host.** `crab` calls the model API from the host process; the
  key does not enter the sandbox (the host-sandbox mode above is the exception).
- **`crabd`'s token** is 256 bits per sandbox, sent in the first frame of every connection
  where one is set (always on Docker; on Vercel), and never logged. On Vercel the sandbox user
  can read its own token, so treat "the guest" as whoever answers on that port.
- **The Vercel token** is never a flag and never a config key: it comes from
  `SANDCRAB_VERCEL_TOKEN` or a `0600` file. It is kept in memory behind a redacted type, and
  the team id, project id and port URLs never reach a client or a sandbox
  ([cloud-vercel.md](cloud-vercel.md#credentials)).
- **The server's clients** are admitted by peer uid, sandboxes belong to the uid that made
  them, mounts must lie under a configured root, and the server never connects anywhere on a
  client's say-so. A synced copy back is staged and mirrored with ignore patterns and git
  control files kept intact; it is still untrusted content
  ([server.md](server.md#what-a-copy-back-never-writes)).
- **Template pins are local integrity**, not provenance ("unchanged since this host built
  it") ([template-pins.md](template-pins.md)).
