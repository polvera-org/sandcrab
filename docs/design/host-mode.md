# Host mode contract: declaring host-owned features

Design note for [polvera-org/sandcrab#102](https://github.com/polvera-org/sandcrab/issues/102) (parent epic [#34](https://github.com/polvera-org/sandcrab/issues/34), informed by the [#99](https://github.com/polvera-org/sandcrab/issues/99) audit and the ACP v1 specification at [`agentclientprotocol.com/protocol/initialization`](https://agentclientprotocol.com/protocol/initialization) and [`agentclientprotocol.com/protocol/extensibility`](https://agentclientprotocol.com/protocol/extensibility), checked 2026-12-09). User-facing reference for today's host-sandbox mode: [`docs/crab.md`](../crab.md#host-sandbox-mode---host-sandbox).

- **Status:** Approved design (2026-12-10; contract frozen for implementation; no code changed in this PR).
- **Context Scope:** `crates/sandcrab-agent` (CLI/REPL, `acp`, planned `serve` [#31](https://github.com/polvera-org/sandcrab/issues/31)) and the CI context-prefix budget in `crates/sandcrab-bench`.
- **Decision:** Build directly on ACP's own capability-negotiation mechanism: map onto standard ACP capabilities wherever one matches (`agentCapabilities.loadSession`/`sessionCapabilities`, `mcpCapabilities`, `session/request_permission` + `mode`, `mcpServers`, `systemPrompt`/`additionalDirectories`, and v1 client display capabilities when features are agent-owned), and declare host-owned feature suppression via a namespaced capability in `clientCapabilities._meta` (`clientCapabilities._meta.sandcrab.hostOwned`, echoed in `agentCapabilities._meta.sandcrab.hostOwned`) backed by one shared startup `HostOwned` surface (`--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` / `settings.json`) for REPL, `serve`, and `acp`. `isolation` is **not** part of that surface: it is set only by `crab acp --host-sandbox` (the one opt-in named in `AGENTS.md` invariant 2) and is only echoed, never accepted, by the shared surface.

---

## 1. Problem & Today's Fragmented Mechanisms

When an embedding host (an orchestrator, editor, or application server) runs `crab`, the host often already owns pieces of the runtime: container/sandbox isolation, the workspace image and headless browser, skill staging or injection, thread history and search, compaction, approval UI, MCP servers, or subagent delegation. Without one contract, every new agent feature grows its own disable flag or silently duplicates what the host already provides, wasting fixed-prefix tokens and creating conflicting behaviour.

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

## 2. Standard ACP Capabilities vs. Sandcrab Extension

ACP v1 `initialize` exchanges `clientCapabilities` and `agentCapabilities` ([`protocol/v1/initialization`](https://agentclientprotocol.com/protocol/v1/initialization)). Before defining any custom capability, we audited every standard and active-RFD `clientCapabilities` field in ACP v1 (checked 2026-12-09) to check its actual meaning, stability, and whether it expresses "the host owns feature X":

### 2.1 Audit of Standard & Draft ACP v1 `clientCapabilities`

| ACP v1 `clientCapabilities` field | Stability (v1 / v2) | Actual ACP meaning | Maps to "host owns feature X"? |
| --- | --- | --- | --- |
| `fs.readTextFile`, `fs.writeTextFile` | **Stable** in v1 (removed in v2) | Client serves `fs/read_text_file` and `fs/write_text_file` RPC callbacks so the agent can delegate file I/O to the client. | **No** (not `isolation`). `crab` runs tools in a Sandcrab sandbox or in-process `LocalExecutor`, never over `fs/*` ([crab.md](../crab.md#what-is-and-is-not-implemented)). Standard editors advertise `fs` while expecting Sandcrab isolation; treating `fs` as "disable sandbox" would silently downgrade security (`AGENTS.md` §1–§2). |
| `terminal` | **Stable** in v1 (removed in v2) | Client serves `terminal/*` RPC callbacks so the agent can run shell commands on the client. | **No** (not `isolation`). Same reason: `crab` never uses `terminal/*`, and standard editors advertising `terminal: true` must stay sandboxed. |
| `auth.terminal` | **Stable** (v1 & v2) | Client can re-invoke the agent in an interactive terminal for `type: "terminal"` auth methods. | **No.** `crab acp` advertises `authMethods: []` and takes provider keys from the environment. |
| `elicitation` (`form`, `url`) | **Stable** (v1 & v2) | Client can render `elicitation/create` structured forms or out-of-band URL flows. | **No.** Structured user input, not tool approval (`session/request_permission`) and not a feature-ownership disable switch. |
| `plan` (`{}`) | **Stable** in v1 (baseline / no cap in v2) | Client can render ID-addressed `plan_update` and `plan_removed` notifications from the agent. | **No.** Display capability for agent-owned plans, not host ownership. |
| `session.configOptions.boolean` (`{}`) | **Stable** in v1 (baseline / no cap in v2) | Client can render `type: "boolean"` session config options. | **No.** UI control capability. |
| `session.compaction` (`{}`) | **Stable** in v1 (baseline / no cap in v2) | Client can render ID-addressed `compaction_update` and `compaction_summary_chunk` updates (and replay them on `session/load`). Agents MUST NOT send those updates in v1 unless advertised. | **No (orthogonal).** It means *"show the agent's compactions in my UI"*, **not** *"I own compaction, turn yours off."* Used as standard ACP display negotiation when `compaction` is **agent-owned**; disabling agent compaction requires our extension. |
| `session.notices` (`{}`) | **Stable** in v1 (baseline / no cap in v2) | Client can render live, non-history `notice` updates (e.g. an unavailable MCP server notice). | **No.** Display capability for agent-emitted notices. |
| `subagents` (`{}`) | **Stable** in v1 (baseline / no cap in v2) | Client can render agent-spawned child sessions (`subagent_update`, `session_message`, `session` tool-call content). | **No (opposite polarity).** It means *"if you spawn subagents, expose them to me as child sessions"*, **not** *"I own delegation, hide your subagent tools."* Used as standard ACP display negotiation when `delegation` is **agent-owned**; suppressing agent delegation requires our extension. |
| `session.commands.skill` (`{}`) | **Active RFD** (`rfds/agent-skills`, not yet stable) | Client can render agent-advertised skills as `skill` entries in `availableCommands` / `available_commands_update`. | **No (orthogonal).** Display/invocation capability for *agent-owned* skills, not a declaration that the host owns skills and the agent must stop scanning `SKILL.md`. |

**Key conclusion:** Every standard `clientCapabilities` field in ACP v1 advertises either client RPC callbacks (`fs`, `terminal`, `elicitation`, `auth.terminal`) or client UI rendering of agent-owned updates (`plan`, `session.compaction`, `session.notices`, `subagents`, RFD `session.commands.skill`) — and in ACP v2 those display flags become baseline with no capability marker at all. ACP has **no standard `clientCapabilities` vocabulary** for *"the host already provides feature X outside ACP, so disable the agent's own tools, daemons, prompts, and persistence for X."*

Per ACP's Extensibility specification ([`protocol/extensibility#advertising-custom-capabilities`](https://agentclientprotocol.com/protocol/extensibility#advertising-custom-capabilities)):
- Standalone or cross-cutting custom capabilities belong in **`clientCapabilities._meta`** (request) and **`agentCapabilities._meta`** (response) (and `capabilities._meta` in ACP v2), under a namespaced key.
- Implementations **must not** create a standard nested capability object (such as `clientCapabilities.session` or `clientCapabilities.fs`) merely to carry `_meta`, because creating that object advertises the standard capability itself.

### 2.2 Explicit Boundary: Standard ACP vs. Sandcrab Extension

| Concern | Mechanism | Standard ACP or Sandcrab extension? |
| --- | --- | --- |
| Capability negotiation container | `initialize` `params.clientCapabilities._meta` and `result.agentCapabilities._meta` | **Standard ACP** (ACP Extensibility spec) |
| Session persistence & lifecycle advertisement | `agentCapabilities.loadSession` (`bool`) and `agentCapabilities.sessionCapabilities.{resume, list, fork, close}` | **Standard ACP** |
| Tool approval delegation & ask/auto mode | `session/request_permission`, `session/set_mode` (`ask` / `auto`), `configOptions` (`mode`) | **Standard ACP** |
| Host-supplied MCP servers & transport support | `agentCapabilities.mcpCapabilities.{http, sse}` and `session/new\|load\|resume` `mcpServers` | **Standard ACP** |
| Host-supplied system prompt & extra roots (including staged skill dirs) | `agentCapabilities.sessionCapabilities.{systemPrompt, additionalDirectories}` and `session/new\|load\|resume` params | **Standard ACP** |
| Rendering agent-owned compaction / subagents / notices / plans | `clientCapabilities.session.compaction`, `clientCapabilities.subagents`, `clientCapabilities.session.notices`, `clientCapabilities.plan` (when those features are **not** host-owned) | **Standard ACP** (v1 display capabilities) |
| Declaring which features the host owns (suppress agent's copy) | `clientCapabilities._meta.sandcrab.hostOwned` (input) and `agentCapabilities._meta.sandcrab.hostOwned` (echoed active set) | **Sandcrab extension** (namespaced under `_meta.sandcrab`, matching `acp/server.rs:500` and `acp/map.rs:309`) |
| Process-start declaration of non-isolation features for REPL, `serve`, and `acp` | `--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` / `settings.json` `host_owned` (never accepts `isolation`) | **Sandcrab CLI / config** |
| Process-start `isolation` (security-boundary startup gate) | `crab acp --host-sandbox` only (a flag of `acp`, no environment variable, no settings key) | **Sandcrab CLI** (`AGENTS.md` invariant 2: "Add no other.") |
| Marking read-only session directories | `session/new\|load\|resume` `params._meta.sandcrab.readOnlyDirectories` | **Existing Sandcrab extension** (`acp/server.rs:500`) |

---

## 3. Shapes Considered & Trade-Offs

### Shape A (Chosen): ACP `clientCapabilities._meta` / `agentCapabilities._meta` Extension + Unified Startup `HostOwned` Surface

One pure Rust type (`HostOwned`, a fixed set of 9 `HostFeature` flags) governs all three front ends (`acp`, `serve`, REPL/`-p`), anchored in ACP's own capability-negotiation flow:

1. **ACP `initialize` capability negotiation:**
   - Standard ACP capabilities carry everything ACP already defines (`agentCapabilities.loadSession` / `sessionCapabilities`, `mcpCapabilities`, `session/request_permission` + `mode`, `mcpServers`, and standard v1 client display capabilities when a feature is agent-owned).
   - Host-owned feature suppression goes in the ACP-specified extension slot: `params.clientCapabilities._meta.sandcrab.hostOwned: [...]`.
   - The agent computes the monotone union `effective = startup ∪ wire` (strictly refusing `isolation` over the wire if not already enabled at process start), updates standard `agentCapabilities` to match, and echoes the settled active list in `result.agentCapabilities._meta.sandcrab.hostOwned`.
2. **Startup declaration (all front ends):**
   - `--host-owned <f1,f2,...>` / `SANDCRAB_AGENT_HOST_OWNED` (and `settings.json`'s `"host_owned"` for REPL and `serve`, never read by `acp`) for every feature except `isolation`, which these sources refuse.
   - In `acp`, `--host-sandbox` is the only way to set `isolation`. It stays a flag of `acp` with no environment variable, so an inherited environment can never turn the sandbox off.

**Pros:**
- **Follows ACP Extensibility verbatim:** Places custom capabilities in `clientCapabilities._meta` and `agentCapabilities._meta` (matching ACP v1 and migrating cleanly to v2's `capabilities._meta`), without creating bogus nested standard objects or colliding with standard `clientCapabilities`.
- **Preserves the isolation security boundary (`AGENTS.md` §1–§2):** An untrusted ACP peer or HTTP caller can never disable Sandcrab's sandbox over the wire; `isolation` stays strictly operator-controlled at process start.
- **Handles pre-`initialize` startup work cleanly:** `SandboxHost::new` (`acp/host.rs:180–210`) validates backend selection, prints `HOST_SANDBOX_NOTICE`, and skips `check_sessions_dir` before reading any JSON-RPC line.
- **One vocabulary across ACP, `serve`, and REPL:** No parallel per-feature flags (`--no-browser`, `--no-memory`, ...), no second profile-file format, and `serve` (`#31`) stays consistent with its "settled once at process start" rule.
- **Safe version skew and bidirectional confirmation in ACP:** A newer host sending `clientCapabilities._meta.sandcrab.hostOwned` to a `0.4.x` agent does not break `initialize` (`0.4.x` ignores `_meta` and omits `agentCapabilities._meta.sandcrab.hostOwned`, letting the host detect an older agent).
- **Zero disruption to generic ACP clients:** Clients sending standard `clientCapabilities` (`fs`, `terminal`, `session.compaction`, `subagents`, etc.) with no `_meta.sandcrab` keep working with full standalone agent defaults.

**Cons:**
- Two input points exist in ACP (process startup and `initialize`), requiring an explicit merge rule. Mitigated because the merge is a pure monotone boolean union (`startup ∪ wire`) with one hard rule (`isolation` is startup-only), settled once at `initialize` before any session opens.

### Shape B (Rejected): Overloading Standard `clientCapabilities` or Splitting ACP Wire from Ad-Hoc CLI/Profile Flags

Either (1) repurposing standard `clientCapabilities` flags (`fs`/`terminal` for `isolation`, `session.compaction` to disable compaction, `subagents` to disable delegation) or (2) using per-session `session/new` `_meta` alongside separate per-feature CLI flags (`--no-browser`, `--no-skills`, ...) or a standalone JSON host-profile file for `serve` and REPL.

**Why rejected:**
1. **Semantic inversion & broken standard clients:** Standard `fs`/`terminal`/`session.compaction`/`subagents` mean *client callbacks* or *displaying agent output*, not *turning off Sandcrab features*. Overloading them would break standard ACP editors (and would break outright under ACP v2, where `session.compaction`, `session.notices`, `plan`, and `subagents` have no capability flags).
2. **Security & startup timing mismatch:** `isolation` cannot be toggled over the wire without violating Invariants 1–2, and `check_sessions_dir` / backend checks run in `SandboxHost::new` before `initialize` arrives.
3. **Contract drift across front ends:** `serve` (OpenAI Responses HTTP/UDS, `#31`) has no `initialize` handshake and REPL has no wire protocol, forcing a second configuration surface if not unified around one `HostOwned` model.
4. **Per-session contradiction:** Varying ownership per `session/new` makes connection-level `agentCapabilities` (`loadSession`, `sessionCapabilities.resume`, `list`, `fork`) inaccurate and introduces resume mismatches.

*(A pure startup-only profile file with no ACP `clientCapabilities._meta` / `agentCapabilities._meta` negotiation was also rejected: it abandons ACP's built-in capability handshake, cannot acknowledge active ownership back to an ACP client for version-skew detection, and cannot let an ACP client declare non-isolation features it owns when launched through a generic wrapper.)*

---

## 4. Feature Catalog & Agent Behaviour

All 10 feature identifiers are frozen as lowercase ASCII strings. When a feature is **not** declared in `HostOwned`, the agent keeps its default standalone behaviour (safe default for standard ACP clients, `serve`, and REPL).

### Summary Matrix

| Feature | Default (agent-owned) | When host-owned | Prefix impact when host-owned |
| --- | --- | --- | --- |
| `isolation` | Sandcrab backend (`docker` / `libkrun` / `firecracker`) + `crabd` | In-process `LocalExecutor` (set only by `acp --host-sandbox`; no sandbox, no `crabd`, no reaper/sweep) | Drops sandbox-only prompt text (`noexec /tmp`, `$HOME`, template & template browser note) |
| `browser` | Template browser note (`prompt.rs:152–165`); future `#41` daemon, skill & tools | No browser tools, no browser daemon, no browser prompt/skill (keeps `file_read` image vision) | Drops browser prompt lines, browser skill, and any browser tool definitions (`0` tokens) |
| `skills` | Future `#38` `SKILL.md` scan, on-demand index & loader (ACP never scans `$HOME`) | Zero `SKILL.md` scanning, no skill index, no skill tool or skill prompt guidance | Drops skill index, prompt section, and skill tool (`0` tokens) |
| `delegation` | Not yet implemented; future subagent / task-spawning tools & prompt (honouring standard `clientCapabilities.subagents` in v1) | All agent subagent/delegation tools hidden; delegation prompt dropped; no child sessions spawned (emits no `subagent_update`) | Drops delegation tools and prompt section (`0` tokens) |
| `memory` | Future `#42` journal-search tool and any future auto-memory store/tools | Journal-search and auto-memory tools hidden; memory prompt dropped; no background memory writes | Drops memory/history-search tools and prompt section (`0` tokens) |
| `knowledge` | Future external-knowledge search/read tools and their prompt section | Knowledge search/read tools hidden; knowledge prompt dropped; no background indexing or network calls | Drops knowledge tools and prompt section (`0` tokens) |
| `compaction` | Auto-compaction at `--compact-at` + 1× overflow compaction (`engine/turn.rs:774`) + `/compact` (honouring standard `clientCapabilities.session.compaction` for v1 updates) | Disables auto-compaction, **silent overflow compaction**, and `Op::Compact` / `/compact`; returns `context_limit` immediately; emits no `compaction_update`; keeps `result_cap` & `usage_update` | `0` fixed-prefix change (no compaction tool/section) |
| `sessions` | Writes JSONL journals + `.events` under `sessions_dir`; advertises standard `loadSession`/`resume`/`list`/`fork` | No disk journals or `.events`; skips `check_sessions_dir` at startup; standard `loadSession: false`, omits `resume`/`list`/`fork`; also hides journal-search tool | Drops journal-search tool if present (`0` tokens) |
| `approvals` | Agent-local approval prompts/policies (REPL/`serve`); standard ACP `ask` delegates via `session/request_permission` | No agent-local approval store/UI/allowlists; in ACP changes nothing on the wire or in the prompt (standard `ask` → `session/request_permission` stays, `# Approvals` stays) | Drops `# Approvals` section (~44 tokens) in `serve`/REPL only; `0` change in ACP |
| `mcp` | CLI/REPL/`serve` load saved MCP servers (`#37`) + explicit per-session servers; ACP already ignores saved settings | Never reads MCP servers from saved settings or project `.mcp.json`; connects only to standard host-passed `mcpServers` (if none, omits `# Tools of the host application`) | Drops `# Tools of the host application` when no host MCP servers are passed (`0` tokens) |

### Detailed Per-Feature Semantics

1. **`isolation`** *(set only by `crab acp --host-sandbox`; requires cargo feature `host-sandbox`)*
   - **Behaviour:** Runs tools in-process through `LocalExecutor` (`crates/sandcrab-agent/src/acp/local.rs`) using `sandcrab-guest` tool code directly. Skips sandbox creation, `crabd`, orphan sweep (`acp/host.rs:273`), and Docker `reap-on-exit` (`acp/host.rs:300`). Enforces `_meta.sandcrab.readOnlyDirectories` on mutating file tools and scrubs only the active provider's model key variable from `bash`/`process_start` environments (aligned with [#103](https://github.com/polvera-org/sandcrab/issues/103), keeping other providers' proxied keys intact).
   - **Prompt:** Uses the host-environment wording in `prompt.rs:42–48,69–89,129–133`; omits sandbox-only lines (`noexec /tmp`, ephemeral `$HOME`, template name, and template browser note at `prompt.rs:150`). Also suppresses or adjusts the "Leave a requested dev server running when you finish" guidance (`prompt.rs:185`, tracked in [#104](https://github.com/polvera-org/sandcrab/issues/104)).
   - **Only opt-in:** `--host-sandbox` stays a flag of `acp` with no `env =` (`cli.rs:481`, pinned by `host_sandbox_is_a_flag_of_acp_only`), so a variable inherited from a shell can never turn the sandbox off. `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED` and `settings.json` `host_owned` reject the name `isolation` with exit 1 (`isolation is set only by \`acp --host-sandbox\``), on every front end including `acp`. `isolation` appears in `agentCapabilities._meta.sandcrab.hostOwned` as output only.
   - **Notice & guards:** Prints `HOST_SANDBOX_NOTICE` to stderr on every start. Refused on REPL/`-p`/`serve` and refused over the ACP wire (even if the client advertises standard `fs` or `terminal`). Refused when combined with `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`, `--template`, `--network`, or `--env`.

2. **`browser`**
   - **Behaviour:** Agent starts no browser daemon, injects no bundled browser skill, and exposes no browser tools (`#41`). Any future CLI/config flag enabling the agent's browser fails closed at startup when `browser` is host-owned.
   - **Prompt & tools:** Omits `prompt.rs:152–165` (both the `render` template browser line and the "No headless browser is installed here" warning) regardless of backend or template, and omits any future `#41` browser tool definitions and skill entry.
   - **What stays on:** `file_read` and `download` image viewing (`prompt.rs:166–175`, `media.rs`) remain enabled — inspecting screenshots is a core file/vision capability that hosts with their own browser still depend on.

3. **`skills`**
   - **ACP ambient-files invariant (always on in ACP, even when `skills` is *not* host-owned):** Matching `acp/host.rs:174` (which ignores `.env`, `settings.json`, and `credentials.json`), ACP mode **never** scans ambient user skill directories under `$HOME`. When `skills` is agent-owned in ACP, `#38` discovers skills *only* from the directories explicitly handed to the session (`cwd`, `additionalDirectories`, or an explicit skill-root parameter added by `#38`), reads them without requiring `crabd` (using host-side safe file I/O like `instructions.rs` or the active `ToolExecutor`), and injects no bundled skills for features that are host-owned (such as `browser`).
   - **When `skills` is host-owned:** The agent turns `#38` off completely — zero `SKILL.md` discovery (neither `$HOME` nor session directories), zero bundled skills, no skill index in `EngineConfig::preamble` or the system prompt, no skill-loading tool in `Prefix.tools`, and no skill entries in `availableCommands` (even if a client advertises RFD `session.commands.skill`). The host delivers skills itself (for example via standard `systemPrompt` append and `file_read`, or via MCP).
   - **Guidance for hosts that stage `SKILL.md` files for the agent to load:** A host that stages skill directories into the session and wants `crab` to build the on-demand index over those staged files does **not** put `skills` in `hostOwned`; ACP's ambient-files invariant already prevents a second `$HOME` skill set from leaking in.

4. **`delegation`**
   - **Behaviour:** Forward-compatible in v0.5.0 (accepted and echoed, no-op until subagents exist). Once subagent/delegation features are added, host-owned `delegation` removes all agent delegation/subagent tool definitions from `Prefix.tools`, drops delegation guidance from the system prompt, and refuses any internal subagent spawn — even if the client advertised standard `clientCapabilities.subagents: {}`. Hosts continue to expose their own delegation tools over MCP or `caller_tools`.
   - **When agent-owned (future):** Honour standard `clientCapabilities.subagents: {}` in ACP v1 to decide whether to emit `subagent_update` / `session_message` notifications for child sessions.

5. **`memory`, `knowledge`** *(the optional extensions; `memory` covers both session-history search from `#42` and future auto-memory)*
   - **Behaviour:** Forward-compatible in v0.5.0. When `#42`, auto-memory or external knowledge lands, host-owned `memory` / `knowledge` omits its search/read tools and prompt sections, and disables any background extraction, indexing or network calls. Each is selected independently: disabled (the default), a plugin adapter, or host-owned; a host-owned one never also runs a plugin (refused before the session starts). A missing flag is never consent: the host keeps its caller tools without being granted ownership.
   - **Relationship to `sessions`:** `memory` governs **model-facing** search/memory tools and prompts; `sessions` governs on-disk journal persistence and standard ACP session lifecycle (`loadSession`, `resume`, `fork`, `list`). A host that owns thread search and workspace memory while still letting the agent keep per-session journals for `session/resume` declares `memory` without declaring `sessions`. Conversely, declaring `sessions` host-owned means no journals exist to search, so any journal-search tool is automatically hidden even if `memory` was not also listed.

6. **`compaction`**
   - **Behaviour:** Sets `ContextConfig::compact_at_pct = 0` **and** disables silent overflow compaction in `engine/turn.rs:774` (via an explicit `ContextConfig::allow_overflow_compact: bool = false`). When the provider returns `ContextTooLong`, the turn fails immediately with `TurnOutcome::ContextFull` → ACP `-32603` (`data.kind = "context_limit"`), preserving the conversation so the host can compact and retry. `Op::Compact` (and REPL `/compact`, and ACP `/compact`, §5.7) returns an error (`compaction is owned by the host`). Emits zero compaction updates even if the client advertised standard `clientCapabilities.session.compaction: {}`.
   - **When agent-owned:** Standard `clientCapabilities.session.compaction: {}` turns on standard ACP v1 `compaction_update` notifications alongside `usage_update`, and `/compact` runs over `session/prompt`: the wire contract is §5.7.
   - **What stays on:** `ContextConfig::result_cap` (sizing individual tool outputs to remaining window room) and per-request `usage_update` notifications (`used`, `size`, cache counts) stay active so the host gets accurate context-usage telemetry and single tool results do not blow the window mid-turn.
   - **Conflict check:** `--compact-at` is declared with `env = "SANDCRAB_AGENT_COMPACT_AT"` and `default_value_t = 70` (`cli.rs:709`), so it always has a value; the check looks at where the value came from, not at the value alone. **Explicit** means clap's `ArgMatches::value_source("compact_at")` is anything other than `ValueSource::DefaultValue`: a value on the command line (`ValueSource::CommandLine`) or from `SANDCRAB_AGENT_COMPACT_AT` or its 0.4.x spelling mapped by `with_old_env` (`ValueSource::EnvVariable`). The startup records `compact_at_explicit = source != DefaultValue && compact_at > 0`.
     - The default `70` never conflicts: host-owned `compaction` simply overrides it.
     - An explicit `0` (flag or variable) is accepted as redundant.
     - Host-owned `compaction` at startup (`--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` / `settings.json`) with an explicit `N > 0` fails closed: exit 1 naming both sources.
     - In ACP, `compaction` arriving in `initialize` `clientCapabilities._meta.sandcrab.hostOwned` when startup had `compact_at_explicit` fails `initialize` with `-32602` (`data.kind = "host_mode_conflict"`), exactly like `sessions` with an explicit `--sessions-dir`.

7. **`sessions`**
   - **Behaviour:** `Host::sessions_dir()` returns `None`; `EngineConfig::store` and `EngineConfig::events_store` stay `None`; zero files are written under `<state root>/agent/sessions/`. When declared at process startup, `SandboxHost::new` skips `check_sessions_dir` (`acp/host.rs:208`), allowing read-only `$HOME` containers to start without `SANDCRAB_AGENT_SESSIONS_DIR`.
   - **Standard ACP capabilities:** `initialize` returns `"loadSession": false` and omits `sessionCapabilities.resume`, `list`, and `fork`. Calls to `session/load`, `session/resume`, `session/list`, or `session/fork` fail cleanly (`-32002` / `-32601`, matching existing `acp/server.rs:533`).
   - **CLI / `serve`:** In `serve`, sessions exist in memory only for the daemon's lifetime. In CLI/REPL, no journal is written and `--resume` / `--continue` fail closed at startup.
   - **Conflict check:** Combining host-owned `sessions` with an explicit `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` fails closed (exit 1 at startup, or `-32602` if declared in ACP `initialize` after `--sessions-dir` was set at startup).

8. **`approvals`**
   - **Behaviour:** Disables any agent-local approval prompts, persistent allowlists, or static approval policy files (now and in future REPL/`serve` policy features).
   - **Standard ACP interaction:** In ACP, `session/request_permission` **is** the host's standard approval hook (allowing the host to auto-approve calls that stay within its own policy or directories and escalate the rest to the user). Therefore, declaring `approvals` host-owned in ACP **preserves** `mode = ask` (`PermissionExecutor` still sends `session/request_permission` so an ACP host's gate is never silently bypassed) and **never** removes `# Approvals` from the system prompt, in any mode.
   - **Why the prompt does not follow the mode:** `mode` is per session and changes at any time through `session/set_mode` or `session/set_config_option` (`acp/server.rs:744–757,978`), while `session_system_prompt` (`acp/prefix.rs:137`) builds the prompt once at session open and keeps it stable for the whole session so it stays in the prompt cache (`prompt.rs:1–2`). The ACP prompt therefore depends on `HostOwned` only, never on `mode`: a session opened in `auto` and switched to `ask` still has the guidance that explains `permission_denied`.
   - **REPL / `serve`:** Omits `# Approvals` and runs no interactive approval UI or local approval rules (the agent itself runs no approval gate there; the host enforces policy externally). This is fixed at process start, so the prompt stays stable.

9. **`mcp`**
   - **Behaviour:** The agent **never** loads MCP server definitions from saved user settings (`<state root>/agent/settings.json`, `#37`), environment defaults, or project-local `.mcp.json` files. It connects **only** to `mcpServers` explicitly supplied by the host via standard ACP `session/new|load|resume` or per request (`serve`).
   - **Prompt & tools:** If the host supplies zero `mcpServers`, zero MCP tools are registered and `# Tools of the host application` (`acp/prefix.rs:148`) is omitted.
   - **Interaction with `#40` (MCP code mode):** Code mode is off by default and remains independently opt-in; when enabled alongside host-owned `mcp`, it wraps only the host-supplied MCP tools and routes nested tool calls through `PermissionExecutor`.

### Features Intentionally Outside `HostOwned`

- **Mid-turn input (`#35`):** Dormant unless the client sends a concurrent prompt/`Op::Steer`. A host that queues messages on its own side simply does not send concurrent prompts; no switch is needed.
- **MCP code mode (`#40`):** Already opt-in (off by default) and is an execution optimization rather than a duplicate host feature. When enabled under host-owned `isolation`, its Linux seccomp worker must run without `crabd`, and nested calls must traverse `PermissionExecutor`.
- **Cache usage reporting (`#55`):** Pure wire telemetry on `usage_update`; always beneficial for hosts.
- **Project instruction files (`AGENTS.md` / `CLAUDE.md`, `instructions.rs`):** Read from the session's explicitly mounted directories, not ambient user state.

---

## 5. Frozen Contracts & Boundaries

### 5.1 Core Rust Types (`crates/sandcrab-agent/src/host_mode.rs`)

One pure, transport-free module with zero I/O or backend dependencies:

```rust
/// Features an embedding host can declare as host-owned so crab
/// turns its own copy off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFeature {
    Isolation,
    Browser,
    Skills,
    Delegation,
    Memory,
    Knowledge,
    Compaction,
    Sessions,
    Approvals,
    Mcp,
}

/// Immutable set of host-owned features settled at startup (and optionally
/// widened once at ACP `initialize`; the agent's own features narrow).
/// Default: all false (agent owns all).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostOwned {
    pub isolation: bool,
    pub browser: bool,
    pub skills: bool,
    pub delegation: bool,
    pub memory: bool,
    pub knowledge: bool,
    pub compaction: bool,
    pub sessions: bool,
    pub approvals: bool,
    pub mcp: bool,
}
```

Key methods on `HostOwned`:
- `HostOwned::NONE` (`Default`, all `false`), `HostOwned::HOST_SANDBOX` (`isolation: true`, rest `false`), and `HostOwned::all() -> Self` (every feature `true`; used by tests and the prefix budget).
- `HostOwned::parse_names<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> Result<Self, HostModeError>`: trims items, accepts `"none"` only when it is the sole entry (returns `NONE`), deduplicates repeats idempotently, and fails closed with `HostModeError::UnknownFeature { name, valid }` on any unknown name. Used for the ACP wire, where `isolation` is a known name that the merge rule then gates.
- `HostOwned::parse_startup_names<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> Result<Self, HostModeError>`: `parse_names`, then fails closed with `HostModeError::IsolationStartupFlagOnly` (`isolation is set only by \`acp --host-sandbox\``) if `isolation` is present. Used for `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED` and `settings.json` `host_owned`.
- `HostOwned::union(self, other: Self) -> Self`: field-wise logical OR (monotone widening of the host-owned set; the agent's own features only narrow).
- `HostOwned::names(self) -> Vec<&'static str>`: returns active features in canonical enum order (deterministic for ACP `initialize` echo, logs, and tests).
- `HostOwned::contains(self, f: HostFeature) -> bool` / `with(self, f: HostFeature) -> Self`.

### 5.2 ACP Wire Contract (`initialize`)

Following ACP's Extensibility specification (`Advertising custom capabilities`), custom capabilities are carried inside **`clientCapabilities._meta`** (request) and **`agentCapabilities._meta`** (response) under Sandcrab's established `"sandcrab"` namespace (matching `acp/server.rs:500` and `acp/map.rs:309,455,663,694`). No nested standard capability object is created to carry `_meta`.

**Client request (`initialize`):**
```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocolVersion": 1,
    "clientCapabilities": {
      "_meta": {
        "sandcrab": {
          "hostOwned": ["browser", "delegation", "memory"]
        }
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
      },
      "_meta": {
        "sandcrab": {
          "hostOwned": ["isolation", "browser", "delegation", "memory"]
        }
      }
    },
    "agentInfo": { "name": "crab", "title": "Sandcrab coding agent", "version": "0.5.0" },
    "authMethods": []
  }
}
```

*(Note on ACP v2 forward compatibility: when `crab` adopts ACP v2, the same `_meta` object moves cleanly into `capabilities._meta` without changing its schema.)*

**Wire rules:**
1. **Optional input:** If `clientCapabilities`, `clientCapabilities._meta`, `_meta.sandcrab`, or `_meta.sandcrab.hostOwned` is absent or `null`, the wire set is `HostOwned::NONE` (standard ACP clients keep working with zero changes). Standard `clientCapabilities` fields (`fs`, `terminal`, `elicitation`, `plan`, `session`, `subagents`) are accepted and never misinterpreted as `hostOwned`.
2. **Type & value validation:** `clientCapabilities._meta.sandcrab.hostOwned` must be a JSON array of strings, each a valid `HostFeature` name (duplicates allowed; `"none"` is not valid inside the JSON array — send `[]` or omit it). Malformed types or unknown names fail `initialize` with JSON-RPC `-32602` (`Invalid params`, naming the bad entry and valid features).
3. **Monotone merge & isolation gate:**
   - `effective = startup.union(wire)`.
   - If `wire.isolation && !startup.isolation`, `initialize` fails with `-32602` (`data.kind = "host_mode_violation"`): `isolation` can only be enabled at process start, and only by `acp --host-sandbox`. When startup already has it, `"isolation"` on the wire is accepted idempotently.
   - If `wire.sessions && startup_sessions_dir_explicit`, `initialize` fails with `-32602` (`data.kind = "host_mode_conflict"`): cannot disable sessions when `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` was explicitly configured.
   - If `wire.compaction && startup_compact_at_explicit` (an explicit `--compact-at N` / `SANDCRAB_AGENT_COMPACT_AT=N` with `N > 0`; the default `70` is not explicit, see §4.6), `initialize` fails with `-32602` (`data.kind = "host_mode_conflict"`): cannot disable compaction when a compaction threshold was explicitly configured.
4. **Always echoed alongside standard capabilities:** `agentCapabilities._meta.sandcrab.hostOwned` is always present as an array (possibly `[]`) in `0.5.0+` `initialize` responses, listing the settled `effective.names()` in canonical order. Standard `agentCapabilities.loadSession` and `agentCapabilities.sessionCapabilities.resume` (and future `list`/`fork`) reflect `!effective.sessions`.
5. **Immutable after `initialize`:** `effective` is stored once on `Shared` during `initialize` and passed to every session opened on that connection. A second `initialize` cannot change it.
6. **0.4.x version skew:** A `0.5.0+` host talking to a `0.4.x` agent sends `clientCapabilities._meta.sandcrab.hostOwned` safely (`0.4.x` ignores `clientCapabilities._meta` on `initialize`) and detects an older agent from the absence of `agentCapabilities._meta.sandcrab.hostOwned`.

### 5.3 CLI, Environment, REPL, and `serve` Equivalents

Top-level flag on `Cli` (`crates/sandcrab-agent/src/cli.rs`), shared across REPL/`-p`, `acp`, and planned `serve` (`#31`):

```text
--host-owned <FEATURES>    [env: SANDCRAB_AGENT_HOST_OWNED]
    Comma-separated features owned by the embedding host (agent turns its own
    copy off): browser, skills, delegation, memory, compaction, sessions,
    approvals, mcp; or `none` to clear saved/env defaults. `isolation` is not
    accepted here: it is set only by `crab acp --host-sandbox`.
```

*(Because the env var starts with `SANDCRAB_AGENT_`, `cli::with_old_env` in `cli.rs:881` handles it with zero special casing.)*

`--host-owned`, `SANDCRAB_AGENT_HOST_OWNED` and `settings.json` `host_owned` are parsed with `HostOwned::parse_startup_names`: the name `isolation` in any of them is refused with exit 1 and `isolation is set only by \`acp --host-sandbox\``, on every front end including `acp`. A variable left in an editor's environment can therefore never start `acp` without a sandbox.

**Config file (`settings.json`, `crates/sandcrab-agent/src/settings.rs`):**
- Add optional field `#[serde(default, skip_serializing_if = "Option::is_none")] pub host_owned: Option<Vec<String>>` to `Settings`.
- Validated via `HostOwned::parse_startup_names` when loaded (an unknown feature name, or `isolation`, returns an error naming `settings.json`, matching `settings.rs:124`). `crab config set host-owned isolation` is refused the same way.
- Managed by `crab config set host-owned <f1,f2>` / `crab config unset host-owned`.
- **Never read by `crab acp`** (preserving `acp/host.rs:174`).

**Precedence by front end:**

| Front end | Precedence (highest wins) | `isolation` allowed? |
| --- | --- | --- |
| **REPL / `-p`** | `--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > `settings.json` `host_owned` > `NONE` | **No** (no source can name it: exit 1; REPL always uses a Sandcrab backend) |
| **`serve` (`#31`)** | `--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > server config / `settings.json` `host_owned` > `NONE` (settled once at start; HTTP requests cannot alter it) | **No** (no source can name it: exit 1; `serve` always uses a Sandcrab backend) |
| **`acp`** | Startup: (`--host-owned` > `SANDCRAB_AGENT_HOST_OWNED` > `NONE`, none of which may name `isolation`) ∪ (`--host-sandbox` ⇒ `isolation`). Wire: `effective = startup ∪ initialize.clientCapabilities._meta.sandcrab.hostOwned`. | **Only through `acp --host-sandbox`**, gated by cargo feature `host-sandbox`; refused from `--host-owned`, the variable and the wire |

**`--context-report` (`cli.rs:769`):** Allow `--host-owned` alongside `--context-report` so operators and benchmarks can inspect the exact byte/token breakdown for any `HostOwned` combination.

### 5.4 How `--host-sandbox` Maps onto `HostOwned` (0.4.x Compatibility)

- `--host-sandbox` on `AcpArgs` (`cli.rs:482`) remains a first-class, non-deprecated flag in 0.4.x and 0.5.x.
- Semantics: `--host-sandbox` is the **only** way to add `HostFeature::Isolation` to the ACP startup `HostOwned` set. It keeps no `env =` and stays a flag of `acp` only (`host_sandbox_is_a_flag_of_acp_only`, `cli.rs:1072`).
- Composition:
  - `crab acp --host-sandbox` ⇒ `HostOwned { isolation: true, ..false }`.
  - `crab acp --host-sandbox --host-owned browser,memory,delegation` ⇒ `{ isolation, browser, memory, delegation }`.
  - `crab acp --host-sandbox --host-owned none` ⇒ refused at startup (contradiction).
  - `crab --host-owned isolation acp`, `crab acp --host-sandbox --host-owned isolation`, and `SANDCRAB_AGENT_HOST_OWNED=isolation crab acp` ⇒ all refused at startup with exit 1 (`isolation is set only by \`acp --host-sandbox\``), never treated as an equivalent spelling.
- **Byte-for-byte prompt compatibility:** `prompt.rs` replaces `ctx.host_sandbox: bool` with `ctx.host_owned: HostOwned` (or keeps `host_sandbox` as a helper method `ctx.host_owned.isolation`). The template browser lines (`prompt.rs:150–165`) are skipped when `ctx.host_owned.isolation || ctx.host_owned.browser`. Therefore a 0.4.x caller running `crab acp --host-sandbox` with no new flags gets the **exact same system prompt and tool list** as today.

### 5.5 Context Prefix Budget Contract (`prefix.rs` & `budget.rs`)

- `PromptContext` (`prompt.rs:16`), `HostPlace` (`acp/prefix.rs:89`), `prompt_context`, and `session_prefix` accept `HostOwned`.
- **Zero-token rule:** For every feature `F` in `HostFeature` other than `Isolation`, setting `F` in `HostOwned` must **never** increase `Prefix::bytes()` or `o200k_base` token count, and must remove every tool definition and system-prompt section owned by `F`.
- `crates/sandcrab-bench/src/agent/budget.rs` continues measuring:
  1. `host_sandbox_prefix` (`HostOwned::HOST_SANDBOX`) against `CEILINGS` at 0, 20, and 100 MCP tools.
  2. `sandbox_prefix` (`HostOwned::NONE`) against `SANDBOX_CEILINGS` at 0 MCP tools.
  3. A new invariant test: `host_owned_prefix(HostOwned::all())` has `<=` tokens than `host_sandbox_prefix` (strictly fewer once future feature tools/prompts exist; host-owned `approvals` changes nothing in the ACP prefix), and toggling each individual feature off verifies zero leaked bytes for that feature's tools and prompt sections.

### 5.6 Existing Codebase Patterns to Mirror

- Extension namespace: `crates/sandcrab-agent/src/acp/server.rs:500` (`params["_meta"]["sandcrab"]`), `crates/sandcrab-agent/src/acp/map.rs:309,455,663,694`.
- Startup validation & fail-closed conflict errors: `crates/sandcrab-agent/src/cli.rs:911` (`check_host_sandbox`), `crates/sandcrab-agent/src/acp/host.rs:180–226` (`SandboxHost::new`).
- Settings JSON validation: `crates/sandcrab-agent/src/settings.rs:28,123` (`Settings`, `SettingsStore::saved`).
- Names, and the removed `CRABAGENT_*` variables: `crates/sandcrab-agent/src/names.rs`.
- Compaction config & overflow path: `crates/sandcrab-agent/src/engine/context.rs:65,113` (`ContextConfig`), `crates/sandcrab-agent/src/engine/turn.rs:774`.
- Fixed prefix assembly & CI ratchet: `crates/sandcrab-agent/src/acp/prefix.rs:64,137` (`session_prefix`, `session_system_prompt`), `crates/sandcrab-bench/src/agent/budget.rs:31–42`.

### 5.7 ACP Compaction Wire Contract (agent-owned compaction, [#135](https://github.com/polvera-org/sandcrab/issues/135))

Frozen 2026-12-13. Checked against the ACP v1 schema and documentation at tag `schema-v1.38.0`
of `agentclientprotocol/agent-client-protocol` (`schema/v1/schema.json`: `ClientSessionCapabilities`,
`CompactionCapabilities`, `CompactionUpdate`, `CompactionStatus`, `UsageUpdate`,
`AvailableCommandsUpdate`, `AvailableCommand`; `docs/protocol/v1/prompt-turn.mdx` "Session compaction";
`docs/protocol/v1/slash-commands.mdx`). This repository vendors no ACP crate: the ACP server is
hand-written, so the schema above is the reference. Everything here applies only while `compaction` is
**agent-owned**; host-owned compaction (§4.6) sends none of it.

**1. The client's capability.** A client that can show compactions sends the standard v1 capability in
`initialize`:

```json
{"jsonrpc":"2.0","id":0,"method":"initialize","params":{
  "protocolVersion":1,
  "clientCapabilities":{"session":{"compaction":{}}}}}
```

The capability is set when `clientCapabilities.session.compaction` is a JSON object (`{}`; members
are ignored). Omitted, `null`, or any other type means unsupported, as the schema says
(`x-deserialize-default-on-error`). It is read once per connection and holds for every session of it.
The agent reports what it settled in its own extension slot, next to `hostOwned`:
`agentCapabilities._meta.sandcrab.compactionUpdates` is `true` when the client advertised the
capability and `compaction` is not host-owned, else `false`. An agent older than this contract omits
the key, so a host can tell it will only send the legacy update (point 4).

**2. The sequence with the capability.** One compaction is one ID-addressed entity. The agent sends
`compaction_update` with `status: "in_progress"`, then exactly one terminal `compaction_update` with the
same `compactionId`: `completed`, `failed`, or `cancelled` (the v1 terminal set; the spec requires a
terminal status once one was reported). `compactionId` is `cmp_` followed by 32 lowercase hex digits
(a random UUID), unique within the session and never reused, also across a resumed session.
`summary`, `error` and `compaction_summary_chunk` follow the spec; this version sends no `summary` and
no `compaction_summary_chunk` (the engine's summary is model-facing text, not a user-facing summary).

- **Manual** (`/compact`, point 5): `in_progress` is sent when the command is accepted, before the
  engine starts; the terminal update when the engine answers.
- **Automatic and overflow** (`reason` `auto` / `overflow`): the engine reports a compaction only when
  it has finished, so `in_progress` and the terminal update are sent back to back. Clients see the same
  sequence for every compaction.

Started:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"compaction_update",
  "compactionId":"cmp_4f1c0e9a2b3d4c5e8f7a6b5c4d3e2f10",
  "status":"in_progress",
  "_meta":{"sandcrab":{"reason":"manual"}}}}}
```

Completed, with the context meter first:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"usage_update","used":21000,"size":200000}}}
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"compaction_update",
  "compactionId":"cmp_4f1c0e9a2b3d4c5e8f7a6b5c4d3e2f10",
  "status":"completed",
  "_meta":{"sandcrab":{"reason":"manual","method":"summary","tokensBefore":150000,"tokensAfter":21000}}}}}
```

Failed:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"compaction_update",
  "compactionId":"cmp_4f1c0e9a2b3d4c5e8f7a6b5c4d3e2f10",
  "status":"failed",
  "error":"compaction failed, the conversation is unchanged: <reason>",
  "_meta":{"sandcrab":{"reason":"manual"}}}}}
```

**3. Where the numbers sit.** `_meta.sandcrab` on `compaction_update` carries:

| Key | On | Value |
| --- | --- | --- |
| `reason` | every update | `auto`, `manual` or `overflow` |
| `method` | `completed` | `stubbed`, `summary` or `dropped` |
| `tokensBefore` | `completed` | what the conversation took of the window before (partly estimated) |
| `tokensAfter` | `completed` | the same after; equals the `used` of the `usage_update` sent just before |
| `nothingToCompact` | `failed`, only then | `true` when the conversation was too short to compact |

`_meta` on `compaction_update` is a patch that replaces the stored value (spec), so every update
carries the whole `_meta.sandcrab` object for its state; the `completed` update carries all four keys.
`error` is set on `failed` and `cancelled` only, with the engine's message.

**Order and the meter.** With the capability, a completed compaction sends `in_progress` (if not sent
already), then `usage_update` with `used` = `tokensAfter` and `size` = the window, then `completed`.
That `usage_update` carries no `_meta`: the numbers are on `compaction_update` only, so a host counts
each compaction once. The next model request sends its own ordinary `usage_update`. A failed or
cancelled compaction changes nothing and sends no `usage_update`.

**When an automatic compaction fails.** The engine's automatic path reports a failure as an error
event whose message starts with `the conversation could not be compacted` and goes on with the whole
conversation; that becomes `in_progress` then `failed` (`reason: "auto"`, also when an earlier overflow
forced it). An overflow compaction that fails, or one cancelled with its turn, sends no
`compaction_update`: the engine reports no compaction there and the turn ends with its own outcome
(`-32603` `context_limit`, or `cancelled`), as today.

**4. Without the capability** the agent sends no `compaction_update`, and a compaction is reported
exactly as before this contract (byte for byte):

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"usage_update","used":21000,"size":200000,
  "_meta":{"sandcrab":{"compaction":{"reason":"auto","method":"stubbed",
    "messagesBefore":80,"messagesAfter":7,"tokensBefore":150000,"tokensAfter":21000}}}}}}
```

**5. `/compact` over `session/prompt`.** ACP v1 runs slash commands as ordinary prompts. A prompt whose
text, trimmed, is `/compact` or starts with `/compact` followed by whitespace runs the engine's manual
compaction and no model turn. Text after the word is ignored in this version (no focus
instructions). A prompt that has the word anywhere else is an ordinary prompt. The command is accepted
only between turns, like `Op::Compact`. The engine's one `Compacted` or `Error` answer to it ends the
command; an error it reports along the way (the journal could not be written, an idle sandbox could not be
stopped) is forwarded as usual and does not. Answers:

| Case | Updates | `session/prompt` answer |
| --- | --- | --- |
| Compacted | point 2 (with the capability) or point 4 (without) | `{"stopReason":"end_turn"}` |
| Nothing to compact | with the capability: `in_progress`, then `failed` with `nothingToCompact: true`; then one short `agent_message_chunk` with the engine's message (`nothing to compact: the conversation is too short to summarise`) | `{"stopReason":"end_turn"}`, not a JSON-RPC error |
| The compaction failed (model error, a budget) | with the capability: `in_progress`, then `failed`; then one `agent_message_chunk` with the engine's message | `{"stopReason":"end_turn"}` |
| `session/cancel` while it runs | with the capability: `in_progress`, then `cancelled` with `error` | `{"stopReason":"cancelled"}` |
| Host-owned compaction | none | today's refusal: JSON-RPC error `-32600`, message `compaction is owned by the host`, `data.kind` = `"host_owned"` |

**6. Advertising the command.** After answering `session/new`, `session/load` and `session/resume`
(once the client knows the session id), the agent sends:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S","update":{
  "sessionUpdate":"available_commands_update",
  "availableCommands":[
    {"name":"compact","description":"Compact the conversation to free context window"}]}}}
```

`name` and `description` are required by the schema. `input` is omitted, since text after the command
is ignored. The list is sent whether or not the client advertised `session.compaction`, and is not sent
when `compaction` is host-owned (the agent has no other command to list then).

**7. Replay.** `session/load` replays no `compaction_update`: the journal keeps the compacted history,
not compaction events. A later version that replays them follows the spec's replay rules.

---

## 6. Failure Modes, Validation & Invariants

| Condition | Behaviour (fail closed) |
| --- | --- |
| Unknown feature name in `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED`, or `settings.json` | Exit code 1 naming the source, unknown value, and valid feature list |
| Unknown feature name or non-array in ACP `initialize` `clientCapabilities._meta.sandcrab.hostOwned` | JSON-RPC `-32602` (`Invalid params`) naming the bad value and valid feature list |
| `isolation` in `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED`, or `settings.json` `host_owned` (any front end, `acp` included) | Exit code 1 (`isolation is set only by \`acp --host-sandbox\``) |
| `isolation` in ACP `initialize` when not enabled at process start | JSON-RPC `-32602`, `data.kind = "host_mode_violation"` (isolation cannot be downgraded over the wire) |
| `isolation` without cargo feature `host-sandbox` | Exit code 1 (matches `acp/host.rs:182`) |
| `isolation` + `--backend` / `SANDCRAB_BACKEND` / `--fake-executor` / `--template` / `--network` / `--env` | Exit code 1 (existing `check_host_sandbox` rules) |
| `--host-sandbox` + `--host-owned none` | Exit code 1 (contradictory flags) |
| `sessions` + `--sessions-dir` / `SANDCRAB_AGENT_SESSIONS_DIR` / `--resume` / `--continue` | Exit code 1 at startup; `-32602` (`data.kind = "host_mode_conflict"`) if `sessions` arrives in `initialize` after explicit `--sessions-dir` |
| `compaction` + explicit `--compact-at <N>` / `SANDCRAB_AGENT_COMPACT_AT=<N>` where `N > 0` (clap value source other than `DefaultValue`) | Exit code 1 at startup; `-32602` (`data.kind = "host_mode_conflict"`) if `compaction` arrives in `initialize` after an explicit `N > 0`. The default `70` and an explicit `0` never conflict |
| `compaction` host-owned + provider returns `ContextTooLong` | No silent compaction; immediate `TurnOutcome::ContextFull` → ACP `-32603` (`data.kind = "context_limit"`) |
| `compaction` host-owned + `Op::Compact` / `/compact` | Returns `EventKind::Error` (`compaction is owned by the host`); history unchanged |
| `sessions` host-owned + `session/load` or `session/resume` | Returns error (`-32002`, matching `acp/server.rs:533`) |

**Invariants that must never break:**
1. **No silent security downgrade (`AGENTS.md` §1–§2):** `isolation` is never a default, never a fallback, set only by `crab acp --host-sandbox` (never by `--host-owned`, an environment variable, `settings.json`, ACP or HTTP, and never implied by standard `clientCapabilities.fs` or `clientCapabilities.terminal`), and always prints `HOST_SANDBOX_NOTICE` to stderr at start.
2. **ACP never reads ambient user files (`acp/host.rs:174`):** Even with `HostOwned::NONE`, `acp` never reads `.env`, `settings.json`, `credentials.json`, saved MCP servers (`#37`), or `$HOME` skills (`#38`).
3. **Standard ACP clients require zero changes:** Standard `clientCapabilities` with no `_meta.sandcrab` yields `HostOwned::NONE` (or `HOST_SANDBOX` if started with `--host-sandbox`).
4. **Idempotency:** Repeating a feature name across `--host-owned` and `initialize` (or `isolation` across `--host-sandbox` and `initialize`) produces the same `HostOwned` set without error.
5. **Stable session prompt:** The system prompt of a session depends on `HostOwned` and startup settings only, never on the session's `mode`, so it stays byte-identical for the whole session.

---

## 7. Rule for New Feature Tickets (and `#34` Backlog Mapping)

### Mandatory Ticket Rule

Every new `crab` feature issue (and every PR implementing one) must include an **`In host mode:`** section specifying:

1. **Standard ACP vs. `HostFeature`:** Whether a standard ACP capability governs it (e.g. a v1 client display capability when agent-owned), and which of the 9 canonical `HostFeature` names suppresses it when the host owns it (or an explicit statement that none applies and why; new `HostFeature` variants require updating this design note first).
2. **Suppression when host-owned:** Exact tools omitted from `Prefix.tools`, prompt/preamble sections omitted (must add `0` tokens to the fixed prefix), runtime side effects skipped (daemons, disk scans, startup checks, settings reads), and any capability/CLI conflict behaviour.
3. **Behaviour under host-owned `isolation` (when the feature itself is agent-owned):** Whether it works without `crabd` / a Sandcrab sandbox, or explicitly fails closed if a Sandcrab sandbox is required.
4. **Verification:** At least one unit test asserting both behaviour suppression and zero prefix-token footprint when its `HostFeature` is set.

### Ready-to-Apply `"In host mode:"` Lines for `#34` (v0.5.0) and `#101` (v0.6.0)

| Issue | Proposed `In host mode:` line |
| --- | --- |
| [#35](https://github.com/polvera-org/sandcrab/issues/35) Mid-turn input | None (`HostOwned` has no switch for mid-turn input; dormant unless the host sends concurrent prompts/`Op::Steer`). Works identically under `isolation`. |
| [#37](https://github.com/polvera-org/sandcrab/issues/37) MCP servers (CLI & API) | Governed by `mcp` (and ACP's existing no-saved-settings invariant): when `mcp` is host-owned, never read MCP servers from `settings.json` or project files; connect only to standard host-passed `mcpServers`, omitting `# Tools of the host application` when empty. |
| [#38](https://github.com/polvera-org/sandcrab/issues/38) Skills loaded on demand | Governed by `skills`: when `skills` is host-owned, perform zero `SKILL.md` discovery, emit no skill index/prompt section, register no skill tool (`0` prefix tokens), and emit no skill entries in `availableCommands`. When agent-owned in ACP, scan only explicitly passed session/skill roots (never `$HOME`) and read files without requiring `crabd` so it works under `isolation`. |
| [#40](https://github.com/polvera-org/sandcrab/issues/40) MCP code mode | Off by default (independent opt-in); respects `mcp` (wraps only host-supplied MCP servers) and `approvals` (nested calls still go through `PermissionExecutor`). Under `isolation`, the Linux seccomp worker must run without `crabd` and fail closed if seccomp cannot be applied. |
| [#55](https://github.com/polvera-org/sandcrab/issues/55) Cache reads/writes in `usage_update` | Always active (pure telemetry); needed especially when `compaction` is host-owned. |
| [#103](https://github.com/polvera-org/sandcrab/issues/103) Keep other providers' proxied keys in bash | Part of `isolation`: scrub only the active session provider's key variable from `bash`/`process_start` environments so other providers' host-injected proxy tokens pass through. |
| [#36](https://github.com/polvera-org/sandcrab/issues/36) Terminal UI *(v0.6.0)* | Standalone client front end only — not used under `acp` (where the host owns the UI); when connected to `serve`, reflects the daemon's startup `HostOwned` settings (e.g. hides `/compact` when `compaction` is host-owned and session list/resume when `sessions` is host-owned). |
| [#41](https://github.com/polvera-org/sandcrab/issues/41) Browser in sandbox *(v0.6.0)* | Governed by `browser`: when `browser` is host-owned, inject no browser skill/prompt lines, register no browser tools (`0` prefix tokens), start no browser daemon, and refuse any browser-enable flag. Under `isolation` alone, sandbox-template browser features are unavailable (`file_read` image viewing stays on). |
| [#42](https://github.com/polvera-org/sandcrab/issues/42) Fork and search sessions *(v0.6.0)* | Split: journal-search tool is governed by `memory` (and hidden automatically when `sessions` is host-owned, `0` prefix tokens); `session/fork` and `session/list` are governed by `sessions` (omitted from standard `agentCapabilities.sessionCapabilities` and refused when `sessions` is host-owned). |
| [#43](https://github.com/polvera-org/sandcrab/issues/43) One-command install *(v0.6.0)* | Standalone install only — hosts that own `isolation` (such as `acp --host-sandbox` on the static musl binary) ship their own runtime image and do not need rootfs downloads or backend setup; `crab doctor` skips backend/rootfs checks when `isolation` is host-owned. |
| [#104](https://github.com/polvera-org/sandcrab/issues/104) Host-mode follow-ups *(v0.6.0)* | Part of `isolation` (adjust dev-server persistence line in `prompt.rs:185` when `isolation` is host-owned) and standard ACP capabilities (`promptCapabilities.image`, `untrusted`). |

---

## 8. Implementation DAG Seams & Verification Surface

Once this design is approved, implementation splits cleanly into four minimal slices (serialized only on shared config structs):

1. **Slice 1 — Core `HostOwned` module (independent):**
   - Add `crates/sandcrab-agent/src/host_mode.rs` (`HostFeature`, `HostOwned`, parser, errors, unit tests). Export from `lib.rs`.
2. **Slice 2 — Engine compaction & prompt/prefix plumbing (depends on Slice 1; parallelizable on disjoint files):**
   - `engine/context.rs` + `engine/turn.rs` + `engine/mod.rs`: add `ContextConfig::allow_overflow_compact: bool` (default `true`) and `ContextConfig::compaction_disabled: bool` (or derive from `HostOwned::compaction`), skip overflow compaction at `turn.rs:774` and reject `Op::Compact` when disabled.
   - `prompt.rs` + `acp/prefix.rs`: pass `HostOwned` into `PromptContext` / `session_prefix`; suppress browser note on `isolation || browser`; suppress `# Approvals` when `approvals` is host-owned in REPL / `serve` only (never in ACP, and never depending on `mode`).
3. **Slice 3 — CLI, settings, and ACP `initialize` wiring (depends on Slices 1 & 2):**
   - `cli.rs` + `settings.rs`: add `--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` (parsed with `parse_startup_names`, so `isolation` is refused; `--host-sandbox` keeps no `env =`), `Settings::host_owned`, `config set/unset host-owned`, conflict validation unifying `check_host_sandbox`, and `--host-owned` support on `--context-report`.
   - `acp/host.rs` + `acp/server.rs`: skip `check_sessions_dir` when startup `sessions` is set; parse `params.clientCapabilities._meta.sandcrab.hostOwned` in `Server::initialize`, enforce monotone union + `isolation` wire refusal + `--sessions-dir` conflict + explicit `--compact-at` conflict (value source recorded at startup), update standard `agentCapabilities`, echo `result.agentCapabilities._meta.sandcrab.hostOwned`, pass effective `HostOwned` into session setup (`sessions_dir`, `EngineConfig`, `PromptContext`).
   - *Shared-file warning:* `cli.rs`, `acp/host.rs`, and `acp/server.rs` are touched here; keep Slice 3 serialized rather than splitting across parallel writers.
4. **Slice 4 — Prefix budget tests & user docs (depends on Slice 3):**
   - `crates/sandcrab-bench/src/agent/budget.rs`: add `HostOwned` prefix monotonicity / zero-leak test alongside existing `CEILINGS` and `SANDBOX_CEILINGS`.
   - `docs/crab.md` + `changes/102-host-mode-contract.md`: document `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED`, and ACP `clientCapabilities._meta.sandcrab.hostOwned` / `agentCapabilities._meta.sandcrab.hostOwned`.

### Verification Surface

- **Unit tests (`cargo test -p sandcrab-agent`):**
  - Parser: valid names, duplicates, `"none"` alone vs combined, unknown name error, canonical ordering, `parse_startup_names` refusing `isolation` while `parse_names` accepts it, `HostOwned::all()` naming all 9 features.
  - CLI validation: `--host-sandbox` composition with `--host-owned`; `isolation` refused with `isolation is set only by \`acp --host-sandbox\`` from `--host-owned` (top-level and with `acp`, with and without `--host-sandbox`), from `SANDCRAB_AGENT_HOST_OWNED=isolation` (REPL and `acp`), and from `settings.json` / `config set host-owned isolation`; `host_sandbox_is_a_flag_of_acp_only` still passes unchanged; `sessions` + `--sessions-dir`/`--resume` refused; `--host-sandbox` + `--host-owned none` refused.
  - Compaction conflict: `--host-owned compaction` with the default `--compact-at` (no flag, no variable) accepted; with `--compact-at 70` on the command line refused; with `SANDCRAB_AGENT_COMPACT_AT=70` (and its 0.4.x spelling) refused; with `--compact-at 0` or `SANDCRAB_AGENT_COMPACT_AT=0` accepted.
  - Engine: host-owned `compaction` skips auto-compaction, skips overflow compaction on `ContextTooLong` (returns `ContextFull` immediately), refuses `Op::Compact`, and still enforces `result_cap`.
  - ACP server (in-memory pipe):
    - Standard `initialize` (including standard `clientCapabilities` such as `fs`, `terminal`, `session.compaction`, `subagents` and no `_meta.sandcrab`) returns all default capabilities and `agentCapabilities._meta.sandcrab.hostOwned: []`, without disabling isolation or any feature.
    - `initialize` with `clientCapabilities._meta.sandcrab.hostOwned: ["browser", "memory", "delegation"]` unions with startup `--host-sandbox`, echoes `["isolation", "browser", "delegation", "memory"]` in `agentCapabilities._meta.sandcrab.hostOwned`.
    - `initialize` with `clientCapabilities._meta.sandcrab.hostOwned: ["isolation"]` without startup `--host-sandbox` returns `-32602` (`host_mode_violation`).
    - `initialize` with `clientCapabilities._meta.sandcrab.hostOwned: ["sessions"]` returns standard `agentCapabilities.loadSession: false`, omits `sessionCapabilities.resume`, writes no journal file, and fails `session/resume`.
    - `initialize` with `clientCapabilities._meta.sandcrab.hostOwned: ["compaction"]` after startup `--compact-at 50` (or `SANDCRAB_AGENT_COMPACT_AT=50`) returns `-32602` (`host_mode_conflict`); after the default `--compact-at` it succeeds and echoes `["compaction"]`.
    - `initialize` with unknown feature returns `-32602`.
    - Startup `sessions` skips `check_sessions_dir` even when the default state dir is unwritable.
    - Host-owned `approvals`: `# Approvals` stays in the ACP system prompt and `session/request_permission` stays active; the prompt is byte-identical before and after `session/set_mode` between `ask` and `auto`.
- **Prefix budget (`cargo test -p sandcrab-bench`):**
  - Existing `the_fixed_prefix_keeps_its_budget` and `a_sandboxed_prefix_keeps_its_budget` pass with unchanged ceilings.
  - New test proves `HostOwned` features add zero tokens and shrink the prefix when expected.
- **Workspace hygiene:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `node scripts/changelog.mjs check`.

---

## 9. Recorded Decisions (2026-12-10)

All five design decisions below were confirmed by the owner on [#105](https://github.com/polvera-org/sandcrab/pull/105):

1. **Namespace key inside `clientCapabilities._meta` / `agentCapabilities._meta`:** `"sandcrab"` (`_meta.sandcrab.hostOwned`), matching every existing ACP extension in `crab` (`acp/server.rs:500`, `acp/map.rs:309,455,663,694`).
2. **`skills` ownership granularity:** One all-or-nothing `skills` feature. ACP already never scans ambient `$HOME` skills (matching `acp/host.rs:174`), so hosts that stage `SKILL.md` directories for `#38` to load on demand simply omit `skills` from `hostOwned`, while listing `skills` turns `#38` completely off.
3. **`approvals` semantics in ACP:** Preserves standard ACP `ask` mode (`session/request_permission` remains active so an embedding host can auto-approve calls allowed by its own policy or folder rules and escalate the rest to the user) and keeps `# Approvals` in the ACP system prompt; `# Approvals` is dropped only in `serve`/REPL. *(Revised in review of #105: the confirmed wording dropped `# Approvals` in ACP `auto` mode, but `mode` changes mid-session through `session/set_mode` while the system prompt is built once at session open and must stay stable for the prompt cache (`prompt.rs:1–2`), so the ACP prompt now depends on `HostOwned` only.)*
4. **Unknown feature names on ACP `initialize`:** Fail closed with JSON-RPC `-32602` (`Invalid params`) rather than ignoring unknown entries.
5. **Scope:** Connection-wide only (settled at startup + `initialize`, no per-session overrides on `session/new`).
