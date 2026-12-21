# Sandcrab

<p align="center">
  <img src="docs/assets/sandcrab-hero.png" alt="The Sandcrab mascot, a coral crab, sealed inside its own glass jar with a teal screw lid" width="320">
</p>

**Sandcrab is an open-source Rust SDK for building agents and running their tools.**

> **Build agents into your Rust application.**
>
> Sandcrab pairs a modular agent with a portable execution environment. Start with Crab's native
> loop, sessions, skills and context management. Let your application take responsibility for the
> parts it already handles. Already have an agent? Use the execution layer on its own.

**Embed the agent** → [Rust tutorial](docs/embedding.md) · **Try crab** → [zero-config start](docs/crab.md#zero-config-start) · **Use the sandbox SDK** → [execution guide](docs/execution.md)

| Reader | You want to | Start with | Guide |
| --- | --- | --- | --- |
| **Rust embedding** | Build the agent loop into your application | `sandcrab-agent`, `AgentBuilder` | [docs/embedding.md](docs/embedding.md) |
| **CLI** | Run the coding agent in a terminal | `crab` | [docs/crab.md#zero-config-start](docs/crab.md#zero-config-start) |
| **ACP/HTTP** | Drive the agent from an editor or an HTTP client | `crab acp`, `crab serve` | [ACP](docs/crab.md#acp-mode) · [Responses HTTP](docs/crab.md#serve-mode) |
| **Standalone execution** | Run code in a sandbox without the agent | `sandcrab-sdk`, `sandcrab`, `sandcrab server` | [docs/execution.md](docs/execution.md) |

## Embed the agent in Rust

`sandcrab-agent` is the Rust agent library behind `crab`. Compose it once with `AgentBuilder`, then
open as many sessions as you need: each session is an ordered conversation with its own history,
tools and context policy, and the application stays in charge of the model client, tool execution
and whatever services it already has.

### First success

The offline example is a code-review application: the agent inspects a change, consults the team's
review policy and returns a recommendation, and the application answers its `issue_lookup` caller
tool. It uses a scripted model and an in-memory store: no provider key, no sandbox, no Docker and
no network.

```sh
cargo run -p sandcrab-agent --example review_session
```

Expected result: exit code 0 and one line (the session id is generated, so yours differs):

```text
session 20261218-222251-329354: first turn answered one caller lookup; the resumed turn reused it.
```

The key lines, in execution order:

```rust
use sandcrab_agent::{AgentBuilder, SessionOptions};

let agent = AgentBuilder::new(model)
    .system("You review changes. Check the linked issue, apply the team review policy and recommend an action.")
    .without_tools()                    // execution choice: no sandbox
    .caller_tool(issue_lookup_tool())    // the application's tool
    .session_store(store.clone())       // unsaved without a store
    .build()?;                          // synchronous: validates, opens nothing

let (handle, mut events) = agent.start(SessionOptions::new().scope(SCOPE)).await?;
handle.prompt("Review PR 42 against the policy and check issue 151.")?;
```

The caller loop answers each `ToolCallWaiting` by its exact call id, closes the session, then
resumes it with the same scope plus `authorize_resume(&id)`; the resumed turn reuses the earlier
lookup. The full walkthrough is [docs/embedding.md](docs/embedding.md), and the source of truth is
[`crates/sandcrab-agent/examples/review_session.rs`](crates/sandcrab-agent/examples/review_session.rs).

### Dependency source

`AgentBuilder` is on the 0.5.2 release line and is not in a published crate yet: v0.5.1 predates
it, and no `sandcrab-*` crate is on crates.io.

```toml
# Verified in this checkout:
sandcrab-agent = { path = "crates/sandcrab-agent" }

# Usable once the branch carrying the builder is pushed:
# sandcrab-agent = { git = "https://github.com/polvera-org/sandcrab", branch = "epic/sandcrab-molting" }

# Unverifiable until 0.5.2 is published (its first publication):
# sandcrab-agent = "0.5.2"
```

### Who owns state, and where code runs

~~~text
Application ─ Rust library / ACP / Responses HTTP ─ session
    │  memory / knowledge: optional scoped reads
    │                                              ├─ turn loop → model
    │                                              ├─ journal, context and skills
    └─ caller tools ← call / result ────────────────┤
                                                   └─ sandbox tools → crabd → workspace

Application with its own loop ─────────────────────→ sandcrab-sdk → sandbox → crabd → workspace
~~~

One `Agent` is built once and reused. The model client (an `Arc`) and the store object are shared;
each `start` or `resume` gets its own history, event stream, executor, journal writer and context
provider. Caller tools belong to the application: the engine emits the call and the application
answers. Memory and knowledge are independent, optional scoped reads beside the application -
memory supplies leads, knowledge supplies attributable sources - and the host or adapter owns
their persistence. `crab acp --host-sandbox` is the one exception to the sandbox path: tools run
in the agent process, and isolation comes entirely from the caller
([execution.md](docs/execution.md#the-acp-host-sandbox-exception)).

### Defaults and one override

Defaults: the native turn loop, native context and compaction, and file skill discovery. Memory
and knowledge are `Disabled`. A session is unsaved until a store is given. Execution is mandatory
and exactly one of `sandbox(spawner)`, `executor_factory(...)` or `without_tools()` - the last
still allows caller tools and provider reads. `build()` rejects a duplicate or conflicting
registration instead of guessing.

The smallest override is the store:

```rust
use sandcrab_agent::ports::store::FileSessionStore;

let store = Arc::new(FileSessionStore::new("sessions".into()));
```

Nothing else in the example changes, and resume now survives a process restart. More single
changes (a context factory, a memory provider) are in
[docs/embedding.md#replace-a-provider](docs/embedding.md#replace-a-provider); the complete
method, default and conflict matrix is
[docs/ownership.md#boundaries-and-ports](docs/ownership.md#boundaries-and-ports).

## Why Sandcrab?

AI coding and computer-use agents need to run untrusted commands, edit files, install packages, and render outputs safely and cheaply:

- **Embeddable Agent**: `AgentBuilder` composes the model client, the execution and six replaceable ports (`context`, `store`, `skills`, `engine`, `memory`, `knowledge`), so the application keeps the parts it already owns. On the 0.5.2 line.
- **Ephemeral Compute, Durable Workspaces**: Spin up fresh sandboxes per turn, mount one or more persistent workspaces (`rw` or `ro`) with a chosen `default_cwd`, tear down immediately, and mutate workspace files from the host between turns (e.g., adding user attachments or handing output from `python-dev` to `render`).
- **Built-In Computer-Use Tools**: Native Rust guest daemon (`crabd`) providing `bash`, `file_read`, `file_write`, `file_edit`, `file_delete`, `file_move`, `list_dir`, `glob`, `grep`, and managed background `process_*` — all with auto-generated JSON Schemas for LLM tool-calling.
- **Curated OCI Templates**: Standard `Dockerfile` + `sandcrab.toml` templates (`base`, `python-dev`, `ts-dev`, `render`, `general`) with SHA-256 artifact pinning, ready for a future template marketplace.
- **Explicit Isolation Backends**: Pluggable `RuntimeBackend` supporting hardened Docker containers (shared kernel, for trusted single-tenant workloads; Linux Docker Engine or Docker Desktop on macOS), Firecracker (Linux KVM microVMs) libkrun (microVMs on Apple Silicon macOS and Linux KVM, with live `virtio-fs` workspaces) and Vercel Sandbox (provider microVMs in the cloud, with synced workspaces). Cloud Hypervisor is planned. Never silently falls back to weaker isolation.

## What it is

A Rust library, CLI and guest daemon that give an AI agent a fresh, disposable Linux
sandbox per task, with the files it works on kept in **persistent workspaces** outside the
sandbox. Every backend runs the same static guest daemon, `crabd`, and speaks the same
length-prefixed JSON-RPC protocol, so a tool call behaves identically on a laptop
(Docker or libkrun), on a KVM server (Firecracker or libkrun) and in a provider's microVM
(Vercel Sandbox).

## Status

V1 (Phase 1), the libkrun backend flow, the server and SDK milestone, the first cloud backend,
and the agent SDK on the 0.5.2 release line. What the server and SDK milestone verified, per
host, and what it did not: [docs/reviews/sdk-milestone-results.md](docs/reviews/sdk-milestone-results.md);
the same for the cloud backend: [docs/reviews/vercel-backend-results.md](docs/reviews/vercel-backend-results.md).
Backlog in [docs/ROADMAP.md](docs/ROADMAP.md#next).

Sandcrab ships the Docker, Firecracker and libkrun backends and a first cloud backend, Vercel
Sandbox (image mode, the default, is verified with the `base` template only). Cloud Hypervisor,
snapshots and the egress proxy are on the roadmap.

| Backend | Hosts | `hardware_isolated` | `multi_tenant_safe` | Workspaces | State |
| --- | --- | --- | --- | --- | --- |
| **Docker** | Linux (Docker Engine); macOS (Docker Desktop, over a token-authenticated loopback TCP relay) | no: shared host kernel, hardened | no | Live bind mount | **Officially supported** for single-tenant and trusted-host workloads. e2e suites pass on both transports |
| **Firecracker** | Linux x86_64 + KVM | yes | no, until `jailer` confinement lands | Block drive, copied in at spawn and synced back at teardown | Real-KVM e2e suite passes. Published ports over vsock tunnels; `unrestricted` network through a tap pool and nftables |
| **libkrun** | macOS Apple Silicon (Hypervisor.framework); Linux x86_64 + KVM | yes | no: the device model runs in-process as the host user | **Live virtio-fs** | e2e suites pass on both platforms. `unrestricted` network through a pinned userspace netstack (gvproxy / passt) behind the helper's egress filter. Release signing with a Developer ID is documented but not yet validated |
| **Vercel Sandbox** (cloud) | Any host that reaches the provider; sandboxes are `linux/amd64` microVMs there | yes: the provider's microVM | yes, for one server uid per tenant ([what it rests on](docs/hosting.md#what-multi_tenant_safe--true-rests-on)) | **Synced**: copied in at spawn, copied back on demand and at destroy | Live e2e passes against real sandboxes in image mode, verified with the `base` template only (spawn 2.6 to 3.8 s through a relay), and in `crabd` upload mode (5.8 to 8.2 s). A run at scale and the soak are **not verified**. No forwards or published ports. [Guide](docs/cloud-vercel.md) |
| Cloud Hypervisor | Linux KVM | | | | Phase 2 |

| Feature | State |
| --- | --- |
| Agent SDK: `AgentBuilder`, six replaceable ports, caller tools, resume; `crab acp` and `crab serve` front ends | Done on the 0.5.2 line (branch-only; not in v0.5.1 and not in a published crate) |
| 16 native tools in `crabd` (`bash`, `file_*`, `list_dir`, `glob`, `grep`, `process_*`, `upload`, `download`) | Done |
| Persistent workspaces: managed or registered host dir, multi-mount `rw`/`ro`, host mutation between turns | Done |
| Templates `base`, `python-dev`, `ts-dev`, `render`, `general` (amd64 and arm64) with host-local image pins | Done; reproducible content digests are a follow-up |
| Network policy `disabled` / `unrestricted`, published ports | Done on Docker, Firecracker and libkrun. Vercel: both policies, no published ports |
| Guest hardening in microVMs (dropped capabilities, `no_new_privs`, pids cap, hardening sysctls, read-only `/proc/sys` and `/sys`; fails closed) | Done; a guest seccomp profile is deferred |
| Connection auth (per-sandbox token on every `crabd` connection) | Done on Docker |
| Egress allowlist (`egress_restricted`), secret injection | **Not enforced** on the local backends: refused at spawn time (Phase 3 proxy). Vercel enforces `egress_restricted` with the provider's domain allowlist (Rust SDK only); secrets are refused there too |
| Synced mounts (copy in, copy back, conflicts, ignore globs) through `crabd` (protocol 0.4) | Done on Vercel |
| `sandcrab server` (Unix socket; Docker, libkrun or Vercel; server API 1.1) and the TypeScript SDK | Done |
| Python SDK | Next |
| Snapshots / fork, browser tools | Later |

**Benchmarks (indicative).** Spawn → ready, p50, `base` template, warm cache, no workspace,
n = 30 per cell. Only the strix-halo run is valid for the Full tier; the others are not (busy host,
drift, or a reduced tier), and the hosts differ, so read these as indicative, not as a ranking:

| Backend | Host | spawn → ready p50 |
| --- | --- | --- |
| Docker | strix-halo (bare-metal AMD Ryzen AI MAX+ 395, NVMe) | 130 ms (teardown ~48 ms, first call ~1.4 ms) |
| libkrun | strix-halo, same run (interleaved with Docker) | 227 ms (teardown ~75 ms, first call ~5.1 ms) |
| Docker | dev-vps (2-vCPU VPS, SSD) | 227 ms (teardown ~100 ms, first call ~3.6 ms) |
| libkrun | mac-m2 (Apple M2 laptop, SSD) | 159 ms (teardown ~29 ms) |
| Firecracker | kvm-dedicated (bare-metal Xeon D-2141I, HDD RAID1) | 685 ms (teardown ~62 ms) |
| libkrun | kvm-dedicated | 424 ms in the Standard-tier run; ~238 ms in a later smoke run, after the per-spawn library hash was removed |
| Docker | kvm-dedicated | ~1.5 s: HDD-bound, not comparable (a bare `docker create` takes ~1 s there) |

Benchmarks at a glance: [docs/site/benchmarks.html](docs/site/benchmarks.html). Full report with every host's caveats: [docs/site/bench-report.html](docs/site/bench-report.html).

## Install

Linux (x86_64 or arm64, glibc 2.39+) and macOS (Apple Silicon):

```sh
curl -fsSL https://raw.githubusercontent.com/polvera-org/sandcrab/main/scripts/install.sh | sh
```

[`scripts/install.sh`](scripts/install.sh) downloads the latest release for your architecture, verifies it against
the release's `SHA256SUMS`, unpacks it under `~/.sandcrab/dist` and links the binaries into `~/.local/bin`. It needs
no root. `SANDCRAB_VERSION=<version>` pins a version.

Prebuilt archives are also published on [GitHub Releases](https://github.com/polvera-org/sandcrab/releases)
for macOS arm64, Linux x86_64 and Linux arm64:

```sh
# pick your target: aarch64-apple-darwin, x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
sha256sum -c sandcrab-<version>-<target>.tar.gz.sha256     # macOS: shasum -a 256 -c ...
tar -xzf sandcrab-<version>-<target>.tar.gz
cd sandcrab-<version>-<target>                             # then follow INSTALL.md
```

- **Linux** binaries need glibc 2.39 or newer (Ubuntu 24.04+, Debian 13+).
- **macOS** binaries are ad-hoc signed, not notarized yet. If a browser downloaded the
  archive, run `xattr -dr com.apple.quarantine .` in the extracted directory.
- **Windows** is not supported natively. Use WSL2 (Ubuntu) with the Linux x86_64 archive and
  the Docker backend (Docker Desktop's WSL integration, or Docker Engine inside WSL).

Host setup for each backend: [docs/hosting.md](docs/hosting.md). Maintainers: CI, release and
e2e workflows are described in [docs/ci.md](docs/ci.md).

## Choosing a backend

The backend is chosen once and kept: `--backend` / `SANDCRAB_BACKEND` (or, for `crab`, the saved
default and then the platform default: libkrun on Apple Silicon macOS, Docker elsewhere), or the
SDK builder. Sandcrab never falls back from one to another.

| Workload | Backend |
| --- | --- |
| Your own agents, trusted code, single-tenant hosts | **Docker**: hardened containers, shared host kernel |
| A separate guest kernel on a developer Mac or a Linux KVM host, with live host-dir workspaces | **libkrun**: microVMs; the VMM runs as your user, so not for hostile multi-tenant code |
| Code from strangers on a Linux KVM server | **Firecracker**: KVM microVMs. Hardware isolated, but `multi_tenant_safe = false` until `jailer` confinement lands |
| More sandboxes than one host holds, or no KVM host at all; you accept a provider, its bill and copied (not shared) folders | **Vercel Sandbox**: one provider microVM per sandbox. Image mode is the default (verified with the `base` template only); read [docs/cloud-vercel.md](docs/cloud-vercel.md) first |
| Planned (Phase 2) | Cloud Hypervisor |

Only the Vercel backend reports `multi_tenant_safe = true`, and for one server uid per tenant
([what it rests on](docs/hosting.md#what-multi_tenant_safe--true-rests-on)); no local backend does. Setup per host: [docs/hosting.md](docs/hosting.md).

## Quickstart (Linux + Docker)

Prerequisites: Linux x86_64 or aarch64, Docker with your user in the `docker` group, Rust
(rustup) with the musl target, and `musl-tools`.

```sh
git clone https://github.com/polvera-org/sandcrab && cd sandcrab
rustup target add "$(uname -m)-unknown-linux-musl"
sudo apt-get install -y musl-tools

scripts/build-crabd.sh                 # static musl crabd, injected into every sandbox
templates/build.sh                     # build the 4 template images and pin them on this host
cargo build --release -p sandcrab-cli
export PATH="$PWD/target/release:$PATH"

sandcrab doctor                        # crabd, Docker, template pins, KVM prerequisites
```

Run commands from the repo root: `./templates` and the default `crabd` path are relative.

```sh
# The backend is always explicit: no default, no fallback.
export SANDCRAB_BACKEND=docker

sandcrab workspace create demo
echo 'print("hello from the host")' | sandcrab workspace put demo hello.py -

sandcrab run -t python-dev -m demo:/workspace -- 'python3 hello.py && python3 --version'
sandcrab tool -m demo:/workspace grep '{"pattern":"hello"}'
sandcrab tool -m demo:/workspace file_edit \
  '{"path":"hello.py","old_string":"host","new_string":"sandbox"}'
sandcrab workspace cat demo hello.py
```

Each `run` / `tool` spawns a fresh sandbox, mounts the workspace, and destroys the sandbox
on exit. The workspace persists. The backend can also be given per command:
`sandcrab --backend docker run ...`. Full reference: [docs/cli.md](docs/cli.md).

**On a Mac (Apple Silicon)** the same commands run in libkrun microVMs. With Docker Desktop
running (it builds the template images):

```sh
brew install libkrun libkrunfw e2fsprogs
export PATH="$(brew --prefix e2fsprogs)/sbin:$PATH"
rustup target add aarch64-unknown-linux-musl
scripts/build-crabd.sh && templates/build.sh
cargo build --release -p sandcrab-cli -p sandcrab-backend-libkrun
target/release/sandcrab libkrun install --helper target/release/sandcrab-krun
target/release/sandcrab doctor --backend libkrun
export SANDCRAB_BACKEND=libkrun
```

Details, including what `install` pins and signs: [docs/hosting.md](docs/hosting.md#2-macos-apple-silicon).

## Rust SDK

```rust
use sandcrab_sdk::{DockerConfig, MountMode, SandboxConfig, Sandcrab};

#[tokio::main]
async fn main() -> sandcrab_sdk::Result<()> {
    // No default backend, no fallback: pick one explicitly. Docker shares the host kernel;
    // add `.require_hardware_isolation(true)` to refuse any backend that is not a microVM.
    let sandcrab = Sandcrab::builder()
        .docker(DockerConfig::default())
        .templates_dir("templates")
        .build()?;

    // Persistent workspaces live on the host; mutate them between agent turns.
    let ws = sandcrab.workspaces();
    ws.create("project")?;
    ws.create("attachments")?;
    ws.put_file("attachments", "spec.md", b"# Spec\nPrint hello.\n")?;

    // Ephemeral sandbox: one rw workspace (the cwd) and one ro workspace.
    let sandbox = sandcrab
        .spawn(
            SandboxConfig::from_template("python-dev")
                .mount("project", "/workspace", MountMode::ReadWrite)
                .mount("attachments", "/attachments", MountMode::ReadOnly)
                .default_cwd("/workspace"),
        )
        .await?;

    sandbox.file_write("hello.py", "print('hello')\n").await?;
    let out = sandbox.bash("python3 hello.py && cat /attachments/spec.md").await?;
    println!("exit={:?}\n{}", out.exit_code, out.stdout);

    // LLM tool use: tool name + JSON input from the model, JSON reply back.
    let reply = sandbox
        .tool_dispatch("grep", serde_json::json!({ "pattern": "hello" }))
        .await
        .expect("sandbox is alive");
    println!("{reply}");

    let timings = sandbox.destroy().await?;
    println!("spawn→ready: {:?}", timings.spawn_ready());
    Ok(())
}
```

Dependencies: `sandcrab-sdk` (feature `docker` is on by default; `firecracker` is opt-in,
Linux only; `libkrun` is opt-in, macOS Apple Silicon and Linux, selected with
`.libkrun(LibkrunConfig)`), `tokio` and `serde_json`. Feed `sandbox.tool_definitions()` (or `sandcrab
tools schema`) to the model as its tool list. More in the crate docs
([`crates/sandcrab-sdk/src/lib.rs`](crates/sandcrab-sdk/src/lib.rs)).

`cargo add sandcrab-sdk` is unverifiable until the crates are published: no Sandcrab crate is on
crates.io yet. Use a path dependency from this checkout in the meantime
(`sandcrab-sdk = { path = "crates/sandcrab-sdk" }`).

## Server and TypeScript SDK

`sandcrab server` owns one backend (Docker, libkrun or Vercel) and serves local clients on a Unix
socket: sandboxes with labels and TTLs, processes with an exact argv and environment that
are killed with their whole tree, host folders mounted at the same path, and forwards from a
loopback port in the sandbox to a target inside the client. Who may connect is decided by the
peer's uid; each uid sees only its own sandboxes. On Linux it runs as a systemd service, on
macOS as a child of the client.

```ts
import { connect } from "@sandcrab/sdk";

const client = await connect({ socketPath: "/run/sandcrab-server/server.sock" });
const sandbox = await client.createSandbox({ template: "base" });
const r = await sandbox.exec({ argv: ["uname", "-a"], env: {}, timeoutMs: 10_000 });
console.log(r.code, Buffer.from(r.stdout).toString());
await sandbox.destroy();
```

`@sandcrab/sdk` is not on a registry yet: install the built tarball
(`npm install ./sandcrab-sdk-0.2.0.tgz`) as described in [sdk/typescript/README.md](sdk/typescript/README.md).
Operator guide: [docs/server.md](docs/server.md). Firecracker is not served (it refuses forwards and mounts).
On Vercel, mounts are synced (`delivery: "synced"`), forwards are refused and one server serves one user:
[docs/cloud-vercel.md](docs/cloud-vercel.md).

## crab

`crab` (the crate and Cargo package are `sandcrab-agent`; the old binary name keeps working through 0.5.x) is the
coding agent built on the library, with three front ends: the terminal (REPL or one-shot), `crab acp` for a host
program and `crab serve` for an HTTP client. It runs on Claude, any OpenAI-compatible server, the OpenCode Go plan
(`opencode-go`) or your ChatGPT plan (`crab login chatgpt`):

```sh
cargo build --release -p sandcrab-agent
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env          # never commit .env
target/release/crab                                  # REPL: current directory, platform backend
target/release/crab -p "write a CLI that ..."         # one task
target/release/crab -w myproj --backend docker        # explicit backend and workspace
target/release/crab -w site -t render --port 5173 --network unrestricted \
  --backend docker -p "build and preview the site" --keep-alive 600
```

The backend is `--backend` (or `SANDCRAB_BACKEND`), then the saved default, then the platform's:
libkrun on Apple Silicon macOS, Docker elsewhere. The choice is printed at start, and there is
never a fallback.

Guide: [docs/crab.md](docs/crab.md). ACP: [docs/crab.md#acp-mode](docs/crab.md#acp-mode). Responses API: [docs/crab.md#serve-mode](docs/crab.md#serve-mode).

## Architecture

```mermaid
flowchart TB
    Callers["sandcrab-sdk / sandcrab CLI / crab / sandcrab-bench"] --> Core["sandcrab-core (SandboxManager, WorkspaceRegistry, TemplateRegistry)"]
    Core --> Backends["RuntimeBackend: Docker | Firecracker | libkrun | Vercel"]
    Backends -- "u32-framed JSON-RPC 2.0 over UDS / TCP relay / vsock / WebSocket" --> Guest["crabd (static Rust guest daemon)"]
    Guest --> Tools["bash, process_*, file_*, list_dir, glob, grep, upload, download"]
    Core -. "bind mount (Docker) / ext4 block volume (Firecracker) / virtio-fs (libkrun) / synced copy (Vercel), rw or ro" .-> WS["Persistent workspaces"]
    Tools --> WS
```

| Crate | Role |
| --- | --- |
| [`sandcrab-protocol`](crates/sandcrab-protocol/) | Framing, JSON-RPC envelope, typed tool params / results, JSON Schemas |
| [`sandcrab-guest`](crates/sandcrab-guest/) (`crabd`) | Guest daemon: the tools, `--unix` / `--tcp` / `--vsock` / `--ws`, PID 1 mode and guest hardening for microVMs, `crabd relay` |
| [`sandcrab-archive`](crates/sandcrab-archive/) | Workspace archives for synced mounts: one packer, one safe unpacker, shared by host and guest |
| [`sandcrab-core`](crates/sandcrab-core/) | `RuntimeBackend`, `SandboxManager`, `WorkspaceRegistry`, `TemplateRegistry`, crabd client (reconnecting where a backend asks), workspace sync |
| [`sandcrab-backend-docker`](crates/sandcrab-backend-docker/) | Docker backend (hardened containers, shared kernel) |
| [`sandcrab-rootfs`](crates/sandcrab-rootfs/) | Shared microVM rootfs pipeline (OCI image → read-only ext4 with `crabd`), arch-aware, stamped cache |
| [`sandcrab-backend-firecracker`](crates/sandcrab-backend-firecracker/) | Firecracker backend, pinned kernel and binary, tap pool |
| [`sandcrab-backend-libkrun`](crates/sandcrab-backend-libkrun/) | libkrun backend and its `sandcrab-krun` helper (the VMM), runtime-loaded pinned libkrun, userspace netstack |
| [`sandcrab-backend-vercel`](crates/sandcrab-backend-vercel/) | Vercel Sandbox backend: owned REST client, WebSocket connector to `crabd`, orphan reaping |
| [`sandcrab-sdk`](crates/sandcrab-sdk/) | Public Rust SDK (`Sandcrab`, `Sandbox`, `WorkspaceClient`) |
| [`sandcrab-cli`](crates/sandcrab-cli/) (`sandcrab`) | Operator CLI |
| [`sandcrab-agent`](crates/sandcrab-agent/) (binary `crab`; `sandcrab-agent` alias through 0.5.x) | Agent library (`AgentBuilder`) and the `crab` front ends (Claude, OpenAI-compatible, OpenCode Go, ChatGPT plan) |
| [`sandcrab-bench`](crates/sandcrab-bench/) | Backend benchmark runner |
| [`sandcrab-server`](crates/sandcrab-server/) | Host daemon behind `sandcrab server`: Unix socket, peer-uid check, process and forward connections |
| [`sdk/typescript`](sdk/typescript/) (`@sandcrab/sdk`) | TypeScript client for `sandcrab server` |

Templates: `base` (Debian 13 trixie-slim), `python-dev` (Python 3.15 + uv), `ts-dev`
(Node.js 26 + pnpm + bun + TypeScript, plus `python3`), `render` (Chromium + Playwright +
ffmpeg + ImageMagick + Typst), `general` (`ts-dev` + C toolchain, pip, uv, Chromium +
Playwright, agent-browser, ffmpeg and everyday tools).

## Security model

- **The sandbox is the boundary.** Inside it, `crabd` has no path jail; agents can touch
  anything the sandbox user can. Host-side workspace operations refuse traversal and
  symlink escapes.
- **No silent downgrades.** There is no default backend and no fallback. Each backend
  reports `BackendCapabilities` (`hardware_isolated`, `multi_tenant_safe`,
  `supports_snapshots`, `supports_host_dir_mounts`, `supports_sync`). To refuse any backend without
  hardware isolation, set `require_hardware_isolation` (SDK builder or `SandboxConfig`);
  spawning then fails with `HardwareIsolationRequired`.
- **Docker is hardened, but shares the host kernel.** All capabilities dropped,
  `no-new-privileges`, pinned images, PID / memory / CPU limits, `noexec` `/tmp`, no core
  dumps, host uid:gid, network `none` by default, published ports on `127.0.0.1` only. It
  reports `hardware_isolated = false` and `multi_tenant_safe = false`: use it for your own
  agents and trusted code, not for hostile multi-tenant code. `docker` group membership is
  root-equivalent.
- **Firecracker** is hardware isolated, but reports `multi_tenant_safe = false` until
  the `jailer` (chroot, cgroups, seccomp) is wired in.
- **libkrun** is hardware isolated, but reports `multi_tenant_safe = false`: its device model
  (virtio-fs, vsock, block) runs in the helper process as the host user. TSI, libkrun's
  socket proxy that exposes host loopback, is never enabled implicitly; `unrestricted`
  goes through a pinned netstack behind a default-deny egress filter.
- **microVM guests harden themselves** before user code runs: empty capability bounding set,
  `no_new_privs`, a pids cap, hardening sysctls (no user namespaces, no unprivileged BPF,
  `io_uring` off, ...), read-only `/proc/sys` and `/sys`. A failed step refuses the spawn.
  There is no guest seccomp profile yet ([docs/design/guest-seccomp.md](docs/design/guest-seccomp.md)).
- **Unenforceable policies fail.** `egress_restricted` network policies and `secrets` are
  refused at spawn time rather than ignored. The egress proxy is Phase 3.
- **Pinned inputs.** Template images must match this host's pin, recorded when the host
  built them ([docs/template-pins.md](docs/template-pins.md)). That is local integrity, not
  provenance: image IDs do not reproduce across hosts yet, so only the `FROM` base images are
  digest-pinned in the repo. `--allow-unpinned` overrides on Docker. The Firecracker kernel
  and binaries, the libkrun libraries, netstack and helper, and cached rootfs images are
  SHA-256 pinned and checked through the same fd that is then used (a stat stamp avoids
  re-hashing unchanged files).
- Known open items: two registries with different `SANDCRAB_HOME` can still nest
  workspace roots, and the Docker bind / Firecracker pack paths resolve the workspace path
  after verification (a narrow race; libkrun pins its share roots by fd). The libkrun flow
  review left only low and info findings. See [docs/ROADMAP.md](docs/ROADMAP.md#next).

## Documentation

| | |
| --- | --- |
| [docs/embedding.md](docs/embedding.md) | Rust embedding tutorial: first session, caller tools, resume, replacing a provider |
| [docs/ownership.md](docs/ownership.md) | What the builder can replace, what a host can own, and what runs in each front end |
| [docs/sessions.md](docs/sessions.md) | Session lifecycle, what survives, context budget and compaction |
| [docs/execution.md](docs/execution.md) | Interface and backend matrix, trust boundaries, what has been tested |
| [docs/protocol.md](docs/protocol.md) | Wire protocol, error codes, every tool's params, results and limits; the client ↔ server API |
| [docs/server.md](docs/server.md) | Running `sandcrab server`: config, limits, upgrades, known limits, troubleshooting |
| [sdk/typescript/README.md](sdk/typescript/README.md) | TypeScript SDK |
| [docs/sdk-typescript.md](docs/sdk-typescript.md) | TypeScript SDK on server API 1.1: what changed, synced mounts, errors, tests |
| [docs/cloud-vercel.md](docs/cloud-vercel.md) | Vercel Sandbox backend: credentials, config, `crabd` delivery, limits, cost, what is not verified |
| [docs/design/cloud-backend-vercel.md](docs/design/cloud-backend-vercel.md) | Cloud backend design, with its as-built table |
| [docs/reviews/vercel-backend-review.md](docs/reviews/vercel-backend-review.md) | Cloud backend QA and security review, and what became of each finding |
| [docs/reviews/vercel-backend-results.md](docs/reviews/vercel-backend-results.md) | Cloud backend: every suite run on the integrated branch, the live run, what was not verified |
| [docs/design/server-and-sdk.md](docs/design/server-and-sdk.md) | Server and SDK design, as built |
| [docs/reviews/sdk-milestone-results.md](docs/reviews/sdk-milestone-results.md) | Server and SDK milestone: what was verified where, numbers, what was not |
| [docs/cli.md](docs/cli.md) | `sandcrab` commands, flags, env vars, exit codes |
| [docs/crab.md](docs/crab.md) | crab setup, providers, flags, mounts, ports, caches, images, ACP and serve |
| [docs/hosting.md](docs/hosting.md) | Docker host (hardening), macOS (libkrun, Docker Desktop), Linux KVM host (Firecracker, libkrun), release signing, the cloud backend's host side |
| [docs/ci.md](docs/ci.md) | CI, release and e2e workflows; cutting a release; runners; platform notes |
| [docs/ROADMAP.md](docs/ROADMAP.md) | Phases, status, what is next |
| [docs/design/agent-ports.md](docs/design/agent-ports.md) | The agent's ports and adapters, as built |
| [docs/design/firecracker-backend.md](docs/design/firecracker-backend.md) | Firecracker backend design |
| [docs/design/libkrun-backend.md](docs/design/libkrun-backend.md) | libkrun backend design, netstack, pins, results |
| [docs/design/guest-seccomp.md](docs/design/guest-seccomp.md) | microVM guest hardening |
| [docs/template-pins.md](docs/template-pins.md) | Template pinning model (local integrity now, reproducible later) |
| [docs/reviews/libkrun-backend-review.md](docs/reviews/libkrun-backend-review.md) | libkrun flow review, re-review and follow-up backlog |
| [docs/decisions/0001-phase-1-decisions.md](docs/decisions/0001-phase-1-decisions.md) | V1 decisions (ADR) |
| [docs/decisions/0002-server-and-sdk.md](docs/decisions/0002-server-and-sdk.md) | Server, TypeScript SDK and forwards (ADR) |
| [docs/bench/README.md](docs/bench/README.md) | Running the benchmarks |
| [docs/bench/live-check.md](docs/bench/live-check.md) | Live crab run report (then `crabagent`) |
| [BRIEF.md](BRIEF.md), [AGENTS.md](AGENTS.md) | Product brief; rules for contributors and coding agents |

**Local site** ([docs/site/](docs/site/index.html)): walkthrough of the repo, a 3D
presentation, the benchmark report and the landing page the agent built. Serve it over HTTP (the 3D scenes and the landing page do not work from
`file://`):

```sh
python3 -m http.server -d docs/site 8000     # then open http://127.0.0.1:8000/
```

Published at <https://sandcrab.polvera.org/> on every push to `main` that touches
`docs/site` ([`pages.yml`](.github/workflows/pages.yml)): the landing page at the root, this
index at `/docs.html`. Preview the exact output with `scripts/build-pages.sh _site`.

## License

Apache-2.0, as declared for every crate in [`Cargo.toml`](Cargo.toml).
