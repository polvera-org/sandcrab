# Host mode contract: declaring host-owned features

Design note for [polvera-org/sandcrab#102](https://github.com/polvera-org/sandcrab/issues/102) (parent epic [#34](https://github.com/polvera-org/sandcrab/issues/34), informed by the [#99](https://github.com/polvera-org/sandcrab/issues/99) audit). User-facing reference for today's host-sandbox mode: [`docs/sandcrab-agent.md`](../sandcrab-agent.md#host-sandbox-mode---host-sandbox).

- **Status:** Proposed design (awaiting owner approval; no code changed in this PR).
- **Context Scope:** `crates/sandcrab-agent` (CLI/REPL, `acp`, planned `serve` [#31](https://github.com/polvera-org/sandcrab/issues/31)) and the CI context-prefix budget in `crates/sandcrab-bench`.
- **Decision:** Introduce one canonical `HostOwned` feature set (9 named features) settled at process start (`--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` / `settings.json` for REPL and `serve`) and optionally narrowed once at ACP `initialize` via `params._meta.sandcrab.hostOwned` (echoed back in `result._meta.sandcrab.hostOwned`). `isolation` remains strictly process-start and ACP-only, with `--host-sandbox` preserved as its permanent shorthand.

---

## 1. Problem & Today's Fragmented Mechanisms

When an embedding host (an orchestrator, editor, or application server) runs `sandcrab-agent`, the host often already owns pieces of the runtime: container/sandbox isolation, the workspace image and headless browser, skill staging or injection, thread history and search, compaction, approval UI, MCP servers, or subagent delegation. Without one contract, every new agent feature grows its own disable flag or silently duplicates what the host already provides, wasting fixed-prefix tokens and creating conflicting behaviour.

Today, host ownership is inferred or toggled through five unrelated mechanisms:

| Mechanism today | Code location | What it covers & what breaks |
| --- | --- | --- |
| `--host-sandbox` | `crates/sandcrab-agent/src/cli.rs:482,911`, `acp/host.rs:181`, `acp/local.rs` | Covers isolation only (in-process `LocalExecutor`). Does not tell the agent whether the host owns browser, skills, memory, delegation, compaction, or sessions. |
| Template browser note suppressed | `crates/sandcrab-agent/src/prompt.rs:150` | Coupled implicitly to `PromptContext::host_sandbox`. A sandboxed host cannot suppress browser prompts/tools independently, and future `#41` browser daemon/skills have no opt-out. |
| `--compact-at 0` / `SANDCRAB_AGENT_COMPACT_AT=0` | `cli.rs:709`, `engine/context.rs:74`, `engine/turn.rs:774` | Disables automatic threshold compaction only; `engine/turn.rs:774` still performs silent overflow compaction once on `ContextTooLong`, and manual `Op::Compact` stays enabled. No ACP capability signal. |
| `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` | `cli.rs:468`, `acp/host.rs:136,204` | Relocates journals but cannot turn journal persistence off. `check_sessions_dir` (`acp/host.rs:136`) fails startup if the directory cannot be created or is owned by another uid. |
| ACP ignores saved settings | `acp/host.rs:174`, `cli.rs:830` | Implicit convention in `SandboxHost::new`: ACP ignores `.env`, `settings.json`, and `credentials.json`. Future `#37` (MCP in settings) and `#38` (user skills under `$HOME`) could accidentally break it, and `serve`/REPL have no equivalent. |

Meanwhile, `crates/sandcrab-bench/src/agent/budget.rs` enforces a CI ratchet on the fixed prompt prefix (`o200k_base` tokens for `host_sandbox_prefix` and `sandbox_prefix`, target `2_500`). Every feature a host owns must drop its tool definitions and system-prompt sections from the prefix so embedded hosts pay zero tokens for features they do not use.

---

## 2. Shapes Considered & Trade-Offs

### Shape A (Chosen): Startup-First `HostOwned` Set + Monotone ACP `initialize` Negotiation

One pure Rust type (`HostOwned`, a fixed set of 9 `HostFeature` flags) governs all three front ends (`acp`, `serve`, REPL/`-p`):

1. **Startup declaration (all front ends):**
   - `--host-owned <f1,f2,...>` / `SANDCRAB_AGENT_HOST_OWNED` (and `settings.json`'s `"host_owned"` for REPL and `serve`, never read by `acp`).
   - In `acp`, `--host-sandbox` is a permanent shorthand that sets `isolation`.
2. **ACP `initialize` wire declaration & echo:**
   - Optional `params._meta.sandcrab.hostOwned: ["browser", ...]` on `initialize`.
   - The agent computes the monotone union `effective = startup ∪ wire` (never weakening startup declarations, and strictly refusing `isolation` over the wire if not already set at startup).
   - The agent reflects `effective` in standard `agentCapabilities` (e.g. `loadSession: false` when `sessions` is host-owned) and echoes the sorted active list in `result._meta.sandcrab.hostOwned`.

**Pros:**
- **Preserves the isolation security boundary (`AGENTS.md` §1–§2):** An untrusted ACP peer or HTTP caller can never disable Sandcrab's sandbox over the wire; `isolation` stays strictly operator-controlled at process start.
- **Handles pre-`initialize` startup work cleanly:** `SandboxHost::new` (`acp/host.rs:180–210`) validates backend selection, prints `HOST_SANDBOX_NOTICE`, and skips `check_sessions_dir` before reading any JSON-RPC line.
- **One vocabulary across ACP, `serve`, and REPL:** No parallel flag sets (`--no-browser`, `--no-memory`, ...), no separate host-profile file parser, and `serve` (`#31`) stays consistent with its "settled once at process start" rule.
- **Safe version skew and bidirectional confirmation in ACP:** A newer host sending `params._meta.sandcrab.hostOwned` to a `0.4.x` agent does not crash `initialize` (`0.4.x` ignores `_meta` and omits `result._meta.sandcrab.hostOwned`, letting the host detect an older agent). A `0.5.0+` agent echoes `result._meta.sandcrab.hostOwned` to confirm exact active ownership.
- **Zero disruption to generic ACP clients:** Clients sending standard ACP `initialize` without `_meta.sandcrab` get all default standalone agent capabilities.

**Cons:**
- Two input points exist in ACP (process startup and `initialize`), requiring an explicit merge rule. Mitigated because the merge is a pure monotone boolean union (`startup ∪ wire`) with one hard rule (`isolation` is startup-only), settled once before any session opens.

### Shape B (Rejected): Wire-First ACP `clientCapabilities` / Per-Session `_meta` (with Separate CLI Flags or Profile File)

Declaring host-owned features primarily inside ACP `clientCapabilities` (or per-session `session/new` `_meta`) and adding a separate host-profile file or per-feature CLI flags (`--no-browser`, `--no-skills`, ...) for `serve` and REPL.

**Why rejected:**
1. **Security & timing mismatch:** `isolation` cannot be toggled over the wire without violating Invariant 1 ("No Silent Security Downgrades") and Invariant 2 (deliberate opt-in exception). Likewise, `check_sessions_dir` and backend validation happen at process startup before `initialize`, so a wire-only contract still breaks in read-only containers unless duplicated at startup.
2. **Split contracts across front ends:** OpenAI Responses clients talking to `sandcrab-agent serve` (`#31`) have no `initialize` handshake, and the REPL has no wire protocol. Putting the primary contract on the ACP wire forces a second mechanism for `serve` and REPL, inviting drift.
3. **ACP schema friction:** Adding custom top-level keys directly to `clientCapabilities` risks colliding with future ACP v1 revisions and strict client SDK validators, whereas `_meta.sandcrab` is already `sandcrab-agent`'s established extension namespace (`acp/server.rs:500`, `acp/map.rs:309`).
4. **Per-session contradictions:** Varying ownership per `session/new` makes connection-level `agentCapabilities` (`loadSession`, `sessionCapabilities.resume`, `list`, `fork`) inaccurate and introduces journal/resume mismatches when a session is reopened with different ownership flags.

*(A third variant — pure startup flags/profile file with no ACP `initialize` wire field at all — was also rejected: it cannot acknowledge active ownership back to an ACP host for version-skew detection, and it forces an external wrapper rather than letting an ACP client declare non-isolation features it owns.)*

---

## 3. Feature Catalog & Agent Behaviour

All 9 feature identifiers are frozen as lowercase ASCII strings. When a feature is **not** declared in `HostOwned`, the agent keeps its default standalone behaviour (safe default for standard ACP clients, `serve`, and REPL).

### Summary Matrix

| Feature | Default (agent-owned) | When host-owned | Prefix impact when host-owned |
| --- | --- | --- | --- |
| `isolation` | Sandcrab backend (`docker` / `libkrun` / `firecracker`) + `crabd` | In-process `LocalExecutor` (`acp` startup-only; no sandbox, no `crabd`, no reaper/sweep) | Drops sandbox-only prompt text (`noexec /tmp`, `$HOME`, template & template browser note) |
| `browser` | Template browser note (`prompt.rs:152–165`); future `#41` daemon, skill & tools | No browser tools, no browser daemon, no browser prompt/skill (keeps `file_read` image vision) | Drops browser prompt lines, browser skill, and any browser tool definitions (`0` tokens) |
| `skills` | Future `#38` `SKILL.md` scan, on-demand index & loader (ACP never scans `$HOME`) | Zero `SKILL.md` scanning, no skill index, no skill tool or skill prompt guidance | Drops skill index, prompt section, and skill tool (`0` tokens) |
| `delegation` | Not yet implemented; future subagent / task-spawning tools & prompt | All agent subagent/delegation tools hidden; delegation prompt dropped; no child sessions spawned | Drops delegation tools and prompt section (`0` tokens) |
| `memory` | Future `#42` journal-search tool and any future auto-memory store/tools | Journal-search and auto-memory tools hidden; memory prompt dropped; no background memory writes | Drops memory/history-search tools and prompt section (`0` tokens) |
| `compaction` | Auto-compaction at `--compact-at` + 1× overflow compaction (`engine/turn.rs:774`) + `/compact` | Disables auto-compaction, **silent overflow compaction**, and `Op::Compact` / `/compact`; returns `context_limit` immediately; keeps `result_cap` & `usage_update` | `0` fixed-prefix change (no compaction tool/section) |
| `sessions` | Writes JSONL journals + `.events` under `sessions_dir`; advertises `loadSession`/`resume`/`list`/`fork` | No disk journals or `.events`; skips `check_sessions_dir` at startup; `loadSession: false`, omits `resume`/`list`/`fork`; also hides journal-search tool | Drops journal-search tool if present (`0` tokens) |
| `approvals` | Agent-local approval prompts/policies (REPL/`serve`); ACP `ask` delegates via `session/request_permission` | No agent-local approval store/UI/allowlists; in ACP preserves `ask` → `session/request_permission` and drops `# Approvals` prompt section when `mode = auto` | Drops `# Approvals` section (~44 tokens) when `mode = auto` or in `serve`/REPL |
| `mcp` | CLI/REPL/`serve` load saved MCP servers (`#37`) + explicit per-session servers; ACP already ignores saved settings | Never reads MCP servers from saved settings or project `.mcp.json`; connects only to host-passed per-session `mcpServers` (if none, omits `# Tools of the host application`) | Drops `# Tools of the host application` when no host MCP servers are passed (`0` tokens) |

### Detailed Per-Feature Semantics

1. **`isolation`** *(startup-only, ACP-only, requires cargo feature `host-sandbox`)*
   - **Behaviour:** Runs tools in-process through `LocalExecutor` (`crates/sandcrab-agent/src/acp/local.rs`) using `sandcrab-guest` tool code directly. Skips sandbox creation, `crabd`, orphan sweep (`acp/host.rs:273`), and Docker `reap-on-exit` (`acp/host.rs:300`). Enforces `_meta.sandcrab.readOnlyDirectories` on mutating file tools and scrubs only the active provider's model key variable from `bash`/`process_start` environments (aligned with [#103](https://github.com/polvera-org/sandcrab/issues/103), keeping other providers' proxied keys intact).
   - **Prompt:** Uses the host-environment wording in `prompt.rs:42–48,69–89,129–133`; omits sandbox-only lines (`noexec /tmp`, ephemeral `$HOME`, template name, and template browser note at `prompt.rs:150`). Also suppresses or adjusts the "Leave a requested dev server running when you finish" guidance (`prompt.rs:185`, tracked in [#104](https://github.com/polvera-org/sandcrab/issues/104)).
   - **Notice & guards:** Prints `HOST_SANDBOX_NOTICE` to stderr on every start. Refused on REPL/`-p`/`serve` and refused over the ACP wire. Refused when combined with `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`, `--template`, `--network`, or `--env`.

2. **`browser`**
   - **Behaviour:** Agent starts no browser daemon, injects no bundled browser skill, and exposes no browser tools (`#41`). Any future CLI/config flag enabling the agent's browser fails closed at startup when `browser` is host-owned.
   - **Prompt & tools:** Omits `prompt.rs:152–165` (both the `render` template browser line and the "No headless browser is installed here" warning) regardless of backend or template, and omits any future `#41` browser tool definitions and skill entry.
   - **What stays on:** `file_read` and `download` image viewing (`prompt.rs:166–175`, `media.rs`) remain enabled — inspecting screenshots is a core file/vision capability that hosts with their own browser still depend on.

3. **`skills`**
   - **ACP ambient-files invariant (always on in ACP, even when `skills` is *not* host-owned):** Matching `acp/host.rs:174` (which ignores `.env`, `settings.json`, and `credentials.json`), ACP mode **never** scans ambient user skill directories under `$HOME`. When `skills` is agent-owned in ACP, `#38` discovers skills *only* from the directories explicitly handed to the session (`cwd`, `additionalDirectories`, or an explicit skill-root parameter added by `#38`), reads them without requiring `crabd` (using host-side safe file I/O like `instructions.rs` or the active `ToolExecutor`), and injects no bundled skills for features that are host-owned (such as `browser`).
   - **When `skills` is host-owned:** The agent turns `#38` off completely — zero `SKILL.md` discovery (neither `$HOME` nor session directories), zero bundled skills, no skill index in `EngineConfig::preamble` or the system prompt, and no skill-loading tool in `Prefix.tools`. The host delivers skills itself (for example via `systemPrompt` append and `file_read`, or via MCP).
   - **Guidance for hosts that stage `SKILL.md` files for the agent to load:** A host that stages skill directories into the session and wants `sandcrab-agent` to build the on-demand index over those staged files does **not** put `skills` in `hostOwned`; ACP's ambient-files invariant already prevents a second `$HOME` skill set from leaking in.

4. **`delegation`**
   - **Behaviour:** Forward-compatible in v0.5.0 (accepted and echoed, no-op until subagents exist). Once subagent/delegation features are added, host-owned `delegation` removes all agent delegation/subagent tool definitions from `Prefix.tools`, drops delegation guidance from the system prompt, and refuses any internal subagent spawn. Hosts continue to expose their own delegation tools over MCP or `caller_tools`.

5. **`memory`** *(covers both session-history search from `#42` and future auto-memory)*
   - **Behaviour:** Forward-compatible in v0.5.0. When `#42` or auto-memory lands, host-owned `memory` omits the journal-search tool and any auto-memory read/write tools from `Prefix.tools`, drops memory/search prompt sections and preambles, and disables any background memory extraction or disk storage under `<state root>/agent/`.
   - **Relationship to `sessions`:** `memory` governs **model-facing** search/memory tools and prompts; `sessions` governs on-disk journal persistence and ACP lifecycle (`session/resume`, `session/load`, `session/fork`, `session/list`). A host that owns thread search and workspace memory while still letting the agent keep per-session journals for `session/resume` declares `memory` without declaring `sessions`. Conversely, declaring `sessions` host-owned means no journals exist to search, so any journal-search tool is automatically hidden even if `memory` was not also listed.

6. **`compaction`**
   - **Behaviour:** Sets `ContextConfig::compact_at_pct = 0` **and** disables silent overflow compaction in `engine/turn.rs:774` (via an explicit `ContextConfig::allow_overflow_compact: bool = false`). When the provider returns `ContextTooLong`, the turn fails immediately with `TurnOutcome::ContextFull` → ACP `-32603` (`data.kind = "context_limit"`), preserving the conversation so the host can compact and retry. `Op::Compact` (and REPL `/compact`, plus any future ACP compact method) returns an error (`compaction is owned by the host`).
   - **What stays on:** `ContextConfig::result_cap` (sizing individual tool outputs to remaining window room) and per-request `usage_update` notifications (`used`, `size`, cache counts) stay active so the host gets accurate context-usage telemetry and single tool results do not blow the window mid-turn.
   - **Conflict check:** Combining host-owned `compaction` with an explicit `--compact-at <N>` (`N > 0`) fails closed at startup (`--compact-at 0` is accepted as redundant).

7. **`sessions`**
   - **Behaviour:** `Host::sessions_dir()` returns `None`; `EngineConfig::store` and `EngineConfig::events_store` stay `None`; zero files are written under `<state root>/agent/sessions/`. When declared at process startup, `SandboxHost::new` skips `check_sessions_dir` (`acp/host.rs:208`), allowing read-only `$HOME` containers to start without `SANDCRAB_AGENT_SESSIONS_DIR`.
   - **ACP capabilities:** `initialize` returns `"loadSession": false` and omits `sessionCapabilities.resume`, `list`, and `fork`. Calls to `session/load`, `session/resume`, `session/list`, or `session/fork` fail cleanly (`-32002` / `-32601`, matching existing `acp/server.rs:533`).
   - **CLI / `serve`:** In `serve`, sessions exist in memory only for the daemon's lifetime. In CLI/REPL, no journal is written and `--resume` / `--continue` fail closed at startup.
   - **Conflict check:** Combining host-owned `sessions` with an explicit `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` fails closed (exit 1 at startup, or `-32602` if declared in ACP `initialize` after `--sessions-dir` was set at startup).

8. **`approvals`**
   - **Behaviour:** Disables any agent-local approval prompts, persistent allowlists, or static approval policy files (now and in future REPL/`serve` policy features).
   - **ACP interaction:** In ACP, `session/request_permission` **is** the host's approval hook. Therefore, declaring `approvals` host-owned in ACP **preserves** `mode = ask` (`PermissionExecutor` still sends `session/request_permission` so an ACP host's gate is never silently bypassed). When the host runs in `mode = auto` (enforcing approvals externally at its own broker/sandbox/MCP boundary), `session_system_prompt` (`acp/prefix.rs:143`) omits the `# Approvals` section, saving ~44 tokens from the fixed prefix.
   - **REPL / `serve`:** Omits `# Approvals` and runs no interactive approval UI or local approval rules (the host enforces policy externally).

9. **`mcp`**
   - **Behaviour:** The agent **never** loads MCP server definitions from saved user settings (`<state root>/agent/settings.json`, `#37`), environment defaults, or project-local `.mcp.json` files. It connects **only** to `mcpServers` explicitly supplied by the host on `session/new|load|resume` (ACP) or per request (`serve`).
   - **Prompt & tools:** If the host supplies zero `mcpServers`, zero MCP tools are registered and `# Tools of the host application` (`acp/prefix.rs:148`) is omitted.
   - **Interaction with `#40` (MCP code mode):** Code mode is off by default and remains independently opt-in; when enabled alongside host-owned `mcp`, it wraps only the host-supplied MCP tools and routes nested tool calls through `PermissionExecutor`.

### Features Intentionally Outside `HostOwned`

- **Mid-turn input (`#35`):** Dormant unless the client sends a concurrent prompt/`Op::Steer`. A host that queues messages on its own side simply does not send concurrent prompts; no switch is needed.
- **MCP code mode (`#40`):** Already opt-in (off by default) and is an execution optimization rather than a duplicate host feature. When enabled under host-owned `isolation`, its Linux seccomp worker must run without `crabd`, and nested calls must traverse `PermissionExecutor`.
- **Cache usage reporting (`#55`):** Pure wire telemetry on `usage_update`; always beneficial for hosts.
- **Project instruction files (`AGENTS.md` / `CLAUDE.md`, `instructions.rs`):** Read from the session's explicitly mounted directories, not ambient user state. If a host ever needs to suppress them, that is a separate session input question rather than a duplicated host subsystem.

---

## 4. Frozen Contracts & Boundaries

### 4.1 Core Rust Types (`crates/sandcrab-agent/src/host_mode.rs`)

One pure, transport-free module with zero I/O or backend dependencies:

```rust
/// Features an embedding host can declare as host-owned so sandcrab-agent
/// turns its own copy off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFeature {
    Isolation,
    Browser,
    Skills,
    Delegation,
    Memory,
    Compaction,
    Sessions,
    Approvals,
    Mcp,
}

/// Immutable set of host-owned features settled at startup (and optionally
/// narrowed once at ACP `initialize`). Default: all false (agent owns all).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostOwned {
    pub isolation: bool,
    pub browser: bool,
    pub skills: bool,
    pub delegation: bool,
    pub memory: bool,
    pub compaction: bool,
    pub sessions: bool,
    pub approvals: bool,
    pub mcp: bool,
}
```

Key methods on `HostOwned`:
- `HostOwned::NONE` (`Default`, all `false`) and `HostOwned::HOST_SANDBOX` (`isolation: true`, rest `false`).
- `HostOwned::parse_names<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> Result<Self, HostModeError>`: trims items, accepts `"none"` only when it is the sole entry (returns `NONE`), deduplicates repeats idempotently, and fails closed with `HostModeError::UnknownFeature { name, valid }` on any unknown name.
- `HostOwned::union(self, other: Self) -> Self`: field-wise logical OR (monotone narrowing).
- `HostOwned::names(self) -> Vec<&'static str>`: returns active features in canonical enum order (deterministic for ACP `initialize` echo, logs, and tests).
- `HostOwned::contains(self, f: HostFeature) -> bool` / `with(self, f: HostFeature) -> Self`.

### 4.2 ACP Wire Contract (`initialize`)

All Sandcrab ACP extensions live under `_meta.sandcrab` (mirroring `params._meta.sandcrab.readOnlyDirectories` in `acp/server.rs:500` and `_meta.sandcrab.*` in `acp/map.rs:309,455,663,694`).

**Client request (`initialize`):**
```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocolVersion": 1,
    "clientCapabilities": {},
    "_meta": {
      "sandcrab": {
        "hostOwned": ["browser", "delegation", "memory"]
      }
    }
  }
}
```

**Agent response (`initialize`):**
```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocolVersion": 1,
    "agentCapabilities": {
      "loadSession": true,
      "promptCapabilities": { "image": false, "audio": false, "embeddedContext": true },
      "mcpCapabilities": { "http": true, "sse": false },
      "sessionCapabilities": {
        "close": {},
        "additionalDirectories": {},
        "systemPrompt": {},
        "resume": {}
      }
    },
    "agentInfo": { "name": "sandcrab-agent", "title": "Sandcrab coding agent", "version": "0.5.0" },
    "authMethods": [],
    "_meta": {
      "sandcrab": {
        "hostOwned": ["isolation", "browser", "delegation", "memory"]
      }
    }
  }
}
```

**Wire rules:**
1. **Optional input:** If `_meta`, `_meta.sandcrab`, or `_meta.sandcrab.hostOwned` is absent or `null`, the wire set is `HostOwned::NONE` (standard ACP clients keep working with zero changes).
2. **Type & value validation:** `_meta.sandcrab.hostOwned` must be a JSON array of strings, each a valid `HostFeature` name (duplicates allowed; `"none"` is not valid inside the JSON array — send `[]` or omit it). Malformed types or unknown names fail `initialize` with JSON-RPC `-32602` (`Invalid params`, naming the bad entry and valid features).
3. **Monotone merge & isolation gate:**
   - `effective = startup.union(wire)`.
   - If `wire.isolation && !startup.isolation`, `initialize` fails with `-32602` (`data.kind = "host_mode_violation"`): `isolation` can only be enabled at process start (`--host-sandbox` or `--host-owned isolation`).
   - If `wire.sessions && startup_sessions_dir_explicit`, `initialize` fails with `-32602` (`data.kind = "host_mode_conflict"`): cannot disable sessions when `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` was explicitly configured.
4. **Always echoed:** `result._meta.sandcrab.hostOwned` is always present as an array (possibly `[]`) in `0.5.0+` `initialize` responses, listing the settled `effective.names()` in canonical order. Standard `agentCapabilities.loadSession` and `sessionCapabilities.resume` (and future `list`/`fork`) reflect `!effective.sessions`.
5. **Immutable after `initialize`:** `effective` is stored once on `Shared` during `initialize` and passed to every session opened on that connection. A second `initialize` cannot change it.
6. **0.4.x version skew:** A `0.5.0+` host talking to a `0.4.x` agent sends `_meta.sandcrab.hostOwned` safely (`0.4.x` ignores `_meta` on `initialize`) and detects an older agent from the absence of `result._meta.sandcrab.hostOwned`.

### 4.3 CLI, Environment, REPL, and `serve` Equivalents

Top-level flag on `Cli` (`crates/sandcrab-agent/src/cli.rs`), shared across REPL/`-p`, `acp`, and planned `serve` (`#31`):

```text
--host-owned <FEATURES>    [env: SANDCRAB_AGENT_HOST_OWNED]
    Comma-separated features owned by the embedding host (agent turns its own
    copy off): isolation (acp only), browser, skills, delegation, memory,
    compaction, sessions, approvals, mcp; or `none` to clear saved/env defaults.
```

*(Because the env var starts with `SANDCRAB_AGENT_`, `cli::with_old_env` in `cli.rs:881` handles it with zero special casing.)*

**Config file (`settings.json`, `crates/sandcrab-agent/src/settings.rs`):**
- Add optional field `#[serde(default, skip_serializing_if = "Option::is_none")] pub host_owned: Option<Vec<String>>` to `Settings`.
- Validated via `HostOwned::parse_names` when loaded (unknown feature name returns an error naming `settings.json`, matching `settings.rs:124`).
- Managed by `sandcrab-agent config set host-owned <f1,f2>` / `sandcrab-agent config unset host-owned`.
- **Never read by `sandcrab-agent acp`** (preserving `acp/host.rs:174`).

**Precedence by front end:**

| Front end | Precedence (highest wins) | `isolation` allowed? |
| --- | --- | --- |
| **REPL / `-p`** | `--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > `settings.json` `host_owned` > `NONE` | **No** (exit 1; REPL always uses a Sandcrab backend) |
| **`serve` (`#31`)** | `--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > server config / `settings.json` `host_owned` > `NONE` (settled once at start; HTTP requests cannot alter it) | **No** (exit 1; `serve` always uses a Sandcrab backend) |
| **`acp`** | Startup: (`--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > `NONE`) ∪ (`--host-sandbox` ⇒ `isolation`). Wire: `effective = startup ∪ initialize._meta.sandcrab.hostOwned`. | **Startup only**, gated by cargo feature `host-sandbox` |

**`--context-report` (`cli.rs:769`):** Allow `--host-owned` alongside `--context-report` so operators and benchmarks can inspect the exact byte/token breakdown for any `HostOwned` combination.

### 4.4 How `--host-sandbox` Maps onto `HostOwned` (0.4.x Compatibility)

- `--host-sandbox` on `AcpArgs` (`cli.rs:482`) remains a first-class, non-deprecated flag in 0.4.x and 0.5.x.
- Semantics: `--host-sandbox` is an exact alias for adding `HostFeature::Isolation` to the ACP startup `HostOwned` set.
- Composition:
  - `sandcrab-agent acp --host-sandbox` ⇒ `HostOwned { isolation: true, ..false }`.
  - `sandcrab-agent acp --host-sandbox --host-owned browser,memory,delegation` ⇒ `{ isolation, browser, memory, delegation }`.
  - `sandcrab-agent acp --host-sandbox --host-owned isolation` ⇒ idempotent `{ isolation }`.
  - `sandcrab-agent acp --host-sandbox --host-owned none` ⇒ refused at startup (contradiction).
  - `sandcrab-agent --host-owned isolation acp` ⇒ identical to `sandcrab-agent acp --host-sandbox` (same `HOST_SANDBOX_NOTICE` on stderr, same `check_host_sandbox` guards, same cargo feature `host-sandbox` gate).
- **Byte-for-byte prompt compatibility:** `prompt.rs` replaces `ctx.host_sandbox: bool` with `ctx.host_owned: HostOwned` (or keeps `host_sandbox` as a helper method `ctx.host_owned.isolation`). The template browser lines (`prompt.rs:150–165`) are skipped when `ctx.host_owned.isolation || ctx.host_owned.browser`. Therefore a 0.4.x caller running `sandcrab-agent acp --host-sandbox` with no new flags gets the **exact same system prompt and tool list** as today.

### 4.5 Context Prefix Budget Contract (`prefix.rs` & `budget.rs`)

- `PromptContext` (`prompt.rs:16`), `HostPlace` (`acp/prefix.rs:89`), `prompt_context`, and `session_prefix` accept `HostOwned`.
- **Zero-token rule:** For every feature `F` in `HostFeature` other than `Isolation`, setting `F` in `HostOwned` must **never** increase `Prefix::bytes()` or `o200k_base` token count, and must remove every tool definition and system-prompt section owned by `F`.
- `crates/sandcrab-bench/src/agent/budget.rs` continues measuring:
  1. `host_sandbox_prefix` (`HostOwned::HOST_SANDBOX`) against `CEILINGS` at 0, 20, and 100 MCP tools.
  2. `sandbox_prefix` (`HostOwned::NONE`) against `SANDBOX_CEILINGS` at 0 MCP tools.
  3. A new invariant test: `host_owned_prefix(HostOwned::all())` has `<=` tokens than `host_sandbox_prefix` (strictly fewer once `approvals`+`auto` or future feature tools/prompts exist), and toggling each individual feature off verifies zero leaked bytes for that feature's tools and prompt sections.

### 4.6 Existing Codebase Patterns to Mirror

- Extension namespace: `crates/sandcrab-agent/src/acp/server.rs:500` (`params["_meta"]["sandcrab"]`), `crates/sandcrab-agent/src/acp/map.rs:309,455,663,694`.
- Startup validation & fail-closed conflict errors: `crates/sandcrab-agent/src/cli.rs:911` (`check_host_sandbox`), `crates/sandcrab-agent/src/acp/host.rs:180–226` (`SandboxHost::new`).
- Settings JSON validation: `crates/sandcrab-agent/src/settings.rs:28,123` (`Settings`, `SettingsStore::saved`).
- Env var naming & 0.4.x aliasing: `crates/sandcrab-agent/src/names.rs:42`, `crates/sandcrab-agent/src/cli.rs:881` (`with_old_env`).
- Compaction config & overflow path: `crates/sandcrab-agent/src/engine/context.rs:65,113` (`ContextConfig`), `crates/sandcrab-agent/src/engine/turn.rs:774`.
- Fixed prefix assembly & CI ratchet: `crates/sandcrab-agent/src/acp/prefix.rs:64,137` (`session_prefix`, `session_system_prompt`), `crates/sandcrab-bench/src/agent/budget.rs:31–42`.

---

## 5. Failure Modes, Validation & Invariants

| Condition | Behaviour (fail closed) |
| --- | --- |
| Unknown feature name in `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED`, or `settings.json` | Exit code 1 naming the source, unknown value, and valid feature list |
| Unknown feature name or non-array in ACP `initialize` `_meta.sandcrab.hostOwned` | JSON-RPC `-32602` (`Invalid params`) naming the bad value and valid feature list |
| `isolation` on REPL / `-p` / `serve` | Exit code 1 (`isolation is only supported in \`sandcrab-agent acp\``) |
| `isolation` in ACP `initialize` when not enabled at process start | JSON-RPC `-32602`, `data.kind = "host_mode_violation"` (isolation cannot be downgraded over the wire) |
| `isolation` without cargo feature `host-sandbox` | Exit code 1 (matches `acp/host.rs:182`) |
| `isolation` + `--backend` / `SANDCRAB_BACKEND` / `--fake-executor` / `--template` / `--network` / `--env` | Exit code 1 (existing `check_host_sandbox` rules) |
| `--host-sandbox` + `--host-owned none` | Exit code 1 (contradictory flags) |
| `sessions` + `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` / `--resume` / `--continue` | Exit code 1 at startup; `-32602` (`data.kind = "host_mode_conflict"`) if `sessions` arrives in `initialize` after explicit `--sessions-dir` |
| `compaction` + `--compact-at <N>` where `N > 0` | Exit code 1 at startup (`--compact-at 0` is allowed) |
| `compaction` host-owned + provider returns `ContextTooLong` | No silent compaction; immediate `TurnOutcome::ContextFull` → ACP `-32603` (`data.kind = "context_limit"`) |
| `compaction` host-owned + `Op::Compact` / `/compact` | Returns `EventKind::Error` (`compaction is owned by the host`); history unchanged |
| `sessions` host-owned + `session/load` or `session/resume` | Returns error (`-32002`, matching `acp/server.rs:533`) |

**Invariants that must never break:**
1. **No silent security downgrade (`AGENTS.md` §1):** `isolation` is never a default, never a fallback, never enabled over ACP or HTTP, and always prints `HOST_SANDBOX_NOTICE` to stderr at start.
2. **ACP never reads ambient user files (`acp/host.rs:174`):** Even with `HostOwned::NONE`, `acp` never reads `.env`, `settings.json`, `credentials.json`, saved MCP servers (`#37`), or `$HOME` skills (`#38`).
3. **Standard ACP clients require zero changes:** Omitting `_meta.sandcrab` yields `HostOwned::NONE` (or `HOST_SANDBOX` if started with `--host-sandbox`).
4. **Idempotency:** Repeating a feature name across `--host-sandbox`, `--host-owned`, and `initialize` produces the same `HostOwned` set without error.

---

## 6. Rule for New Feature Tickets (and `#34` Backlog Mapping)

### Mandatory Ticket Rule

Every new `sandcrab-agent` feature issue (and every PR implementing one) must include an **`In host mode:`** section specifying:

1. **Owning `HostFeature`:** Which of the 9 canonical features governs it (or an explicit statement that none applies and why; new `HostFeature` variants require updating this design note first).
2. **Suppression when host-owned:** Exact tools omitted from `Prefix.tools`, prompt/preamble sections omitted (must add `0` tokens to the fixed prefix), runtime side effects skipped (daemons, disk scans, startup checks, settings reads), and any capability/CLI conflict behaviour.
3. **Behaviour under host-owned `isolation` (when the feature itself is agent-owned):** Whether it works without `crabd` / a Sandcrab sandbox, or explicitly fails closed if a Sandcrab sandbox is required.
4. **Verification:** At least one unit test asserting both behaviour suppression and zero prefix-token footprint when its `HostFeature` is set.

### Ready-to-Apply `"In host mode:"` Lines for `#34` (v0.5.0) and `#101` (v0.6.0)

| Issue | Proposed `In host mode:` line |
| --- | --- |
| [#35](https://github.com/polvera-org/sandcrab/issues/35) Mid-turn input | None (`HostOwned` has no switch for mid-turn input; dormant unless the host sends concurrent prompts/`Op::Steer`). Works identically under `isolation`. |
| [#37](https://github.com/polvera-org/sandcrab/issues/37) MCP servers (CLI & API) | Governed by `mcp` (and ACP's existing no-saved-settings invariant): when `mcp` is host-owned, never read MCP servers from `settings.json` or project files; connect only to host-passed per-session `mcpServers`, omitting `# Tools of the host application` when empty. |
| [#38](https://github.com/polvera-org/sandcrab/issues/38) Skills loaded on demand | Governed by `skills`: when `skills` is host-owned, perform zero `SKILL.md` discovery, emit no skill index/prompt section, and register no skill tool (`0` prefix tokens). When agent-owned in ACP, scan only explicitly passed session/skill roots (never `$HOME`) and read files without requiring `crabd` so it works under `isolation`. |
| [#40](https://github.com/polvera-org/sandcrab/issues/40) MCP code mode | Off by default (independent opt-in); respects `mcp` (wraps only host-supplied MCP servers) and `approvals` (nested calls still go through `PermissionExecutor`). Under `isolation`, the Linux seccomp worker must run without `crabd` and fail closed if seccomp cannot be applied. |
| [#55](https://github.com/polvera-org/sandcrab/issues/55) Cache reads/writes in `usage_update` | Always active (pure telemetry); needed especially when `compaction` is host-owned. |
| [#103](https://github.com/polvera-org/sandcrab/issues/103) Keep other providers' proxied keys in bash | Part of `isolation`: scrub only the active session provider's key variable from `bash`/`process_start` environments so other providers' host-injected proxy tokens pass through. |
| [#41](https://github.com/polvera-org/sandcrab/issues/41) Browser in sandbox *(v0.6.0)* | Governed by `browser`: when `browser` is host-owned, inject no browser skill/prompt lines, register no browser tools (`0` prefix tokens), start no browser daemon, and refuse any browser-enable flag. Under `isolation` alone, sandbox-template browser features are unavailable (`file_read` image viewing stays on). |
| [#42](https://github.com/polvera-org/sandcrab/issues/42) Fork and search sessions *(v0.6.0)* | Split: journal-search tool is governed by `memory` (and hidden automatically when `sessions` is host-owned, `0` prefix tokens); `session/fork` and `session/list` are governed by `sessions` (omitted from `agentCapabilities` and refused when `sessions` is host-owned). |
| [#104](https://github.com/polvera-org/sandcrab/issues/104) Host-mode follow-ups *(v0.6.0)* | Part of `isolation` (adjust dev-server persistence line in `prompt.rs:185` when `isolation` is host-owned) and ACP capabilities (`untrusted`, inline images). |

---

## 7. Implementation DAG Seams & Verification Surface

Once this design is approved, implementation splits cleanly into four minimal slices (serialized only on shared config structs):

1. **Slice 1 — Core `HostOwned` module (independent):**
   - Add `crates/sandcrab-agent/src/host_mode.rs` (`HostFeature`, `HostOwned`, parser, errors, unit tests). Export from `lib.rs`.
2. **Slice 2 — Engine compaction & prompt/prefix plumbing (depends on Slice 1; parallelizable on disjoint files):**
   - `engine/context.rs` + `engine/turn.rs` + `engine/mod.rs`: add `ContextConfig::allow_overflow_compact: bool` (default `true`) and `ContextConfig::compaction_disabled: bool` (or derive from `HostOwned::compaction`), skip overflow compaction at `turn.rs:774` and reject `Op::Compact` when disabled.
   - `prompt.rs` + `acp/prefix.rs`: pass `HostOwned` into `PromptContext` / `session_prefix`; suppress browser note on `isolation || browser`; suppress `# Approvals` when `approvals` is host-owned and `mode == Auto` (or non-ACP).
3. **Slice 3 — CLI, settings, and ACP `initialize` wiring (depends on Slices 1 & 2):**
   - `cli.rs` + `settings.rs`: add `--host-owned` / `SANDCRAB_AGENT_HOST_OWNED`, `Settings::host_owned`, `config set/unset host-owned`, conflict validation unifying `check_host_sandbox`, and `--host-owned` support on `--context-report`.
   - `acp/host.rs` + `acp/server.rs`: skip `check_sessions_dir` when startup `sessions` is set; parse `params._meta.sandcrab.hostOwned` in `Server::initialize`, enforce monotone union + `isolation` wire refusal + `--sessions-dir` conflict, update `agentCapabilities`, echo `result._meta.sandcrab.hostOwned`, pass effective `HostOwned` into session setup (`sessions_dir`, `EngineConfig`, `PromptContext`).
   - *Shared-file warning:* `cli.rs`, `acp/host.rs`, and `acp/server.rs` are touched here; keep Slice 3 serialized rather than splitting across parallel writers.
4. **Slice 4 — Prefix budget tests & user docs (depends on Slice 3):**
   - `crates/sandcrab-bench/src/agent/budget.rs`: add `HostOwned` prefix monotonicity / zero-leak test alongside existing `CEILINGS` and `SANDBOX_CEILINGS`.
   - `docs/sandcrab-agent.md` + `changes/102-host-mode-contract.md`: document `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED`, and ACP `_meta.sandcrab.hostOwned`.

### Verification Surface

- **Unit tests (`cargo test -p sandcrab-agent`):**
  - Parser: valid names, duplicates, `"none"` alone vs combined, unknown name error, canonical ordering.
  - CLI validation: `--host-sandbox` equivalence and composition, `isolation` refused on REPL/`-p`, `sessions` + `--sessions-dir`/`--resume` refused, `compaction` + `--compact-at 70` refused (`--compact-at 0` accepted), `--host-sandbox` + `--host-owned none` refused.
  - Engine: host-owned `compaction` skips auto-compaction, skips overflow compaction on `ContextTooLong` (returns `ContextFull` immediately), refuses `Op::Compact`, and still enforces `result_cap`.
  - ACP server (in-memory pipe):
    - Standard `initialize` without `_meta` returns all default capabilities and `_meta.sandcrab.hostOwned: []`.
    - `initialize` with `hostOwned: ["browser", "memory", "delegation"]` unions with startup `--host-sandbox`, echoes `["isolation", "browser", "delegation", "memory"]`.
    - `initialize` with `hostOwned: ["isolation"]` without startup `--host-sandbox` returns `-32602` (`host_mode_violation`).
    - `initialize` with `hostOwned: ["sessions"]` returns `loadSession: false`, omits `sessionCapabilities.resume`, writes no journal file, and fails `session/resume`.
    - `initialize` with unknown feature returns `-32602`.
    - Startup `sessions` skips `check_sessions_dir` even when the default state dir is unwritable.
    - Host-owned `approvals` keeps `session/request_permission` active in `ask` mode and omits `# Approvals` in `auto` mode.
- **Prefix budget (`cargo test -p sandcrab-bench`):**
  - Existing `the_fixed_prefix_keeps_its_budget` and `a_sandboxed_prefix_keeps_its_budget` pass with unchanged ceilings.
  - New test proves `HostOwned` features add zero tokens and shrink the prefix when expected.
- **Workspace hygiene:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `node scripts/changelog.mjs check`.

---

## 8. Open Questions for the Owner

1. **`skills` ownership granularity:** In ACP mode, ambient `$HOME` skills will never be scanned (matching `acp/host.rs:174`), so a host that stages `SKILL.md` directories for `#38` to load on demand simply omits `skills` from `hostOwned`, while listing `skills` turns `#38` completely off. **Question:** Does any `serve` or REPL use case need a separate switch to disable *only* ambient user `$HOME` skills while keeping project skills on, or is all-or-nothing `skills` (plus ACP's no-`$HOME` invariant) enough? *(Recommendation: keep one `skills` feature.)*
2. **`approvals` semantics in ACP:** This design keeps `session/request_permission` active in `ask` mode even when `approvals` is host-owned (since `session/request_permission` is how ACP delegates approvals to the host), and drops `# Approvals` from the prompt only when `mode = auto`. **Question:** Confirm that `approvals` should preserve `ask` mode rather than forcing `auto`? *(Recommendation: preserve `ask`, never silently bypass an ACP host's permission gate.)*
3. **Unknown feature names on the ACP `initialize` wire:** This design fails closed (`-32602`) on unknown names in `params._meta.sandcrab.hostOwned`, matching Sandcrab's strict validation elsewhere and freezing all 9 roadmap names up front. **Question:** Should ACP `initialize` fail closed on unknown names (catches typos loudly), or ignore unknown names and list them in `result._meta.sandcrab.unknownHostOwned` for forward compatibility across future v0.7+ features? *(Recommendation: fail closed.)*
4. **Connection-wide vs per-session overrides:** This design settles `HostOwned` once at startup + `initialize`, keeping `agentCapabilities` honest and preventing resume mismatches. **Question:** Does any host need per-session overrides on `session/new` (for example, toggling `compaction` per session on one shared ACP process)? *(Recommendation: connection-wide only.)*
