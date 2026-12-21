# Ownership and capability map

Who does what when an application embeds the Sandcrab agent: which pieces the
`AgentBuilder` lets an application replace, which features a host can claim as
its own, and what actually happens in each front end when it does.

This page describes the code on the 0.5.2 line, where `AgentBuilder` lives in
`sandcrab-agent` (it is not in v0.5.1 and not in a published crate). The
as-built design is [agent-ports.md](design/agent-ports.md); the host-ownership
contract is [host-mode.md](design/host-mode.md). Where a design describes a
feature the code does not have yet, this page follows the code.

## How to read this page

The same ownership name means different amounts of behavior in different
interfaces. Every cell below uses one of four labels:

| Label | Meaning |
| --- | --- |
| **Unsupported** | The interface has no code path for the feature. When the syntax still parses (noted per cell), the value is accepted and never read. |
| **Declared** | The value is parsed and stored (in ACP also echoed back to the client), but nothing the agent runs changes because of it. |
| **Suppressed** | The agent's own copy of the feature is turned off for that session. |
| **Executed** | The feature actually runs in that interface, either the agent's own implementation or the host's through it. |

Two rules apply everywhere:

- **An ownership flag is a suppression switch, never a callback.** Claiming
  `memory`, `sessions` or any other name never makes the agent call into the
  host. It only stops the agent from running its own copy. The host's own
  tools or process do the rest, outside the session.
- **A missing flag is never consent.** An extension that is neither claimed nor
  bound is `Disabled`: no prompt bytes, no tool schemas, no calls
  ([ports/mod.rs](../crates/sandcrab-agent/src/ports/mod.rs), `ExtensionBinding`).

The four interfaces are:

- **Rust**: the `AgentBuilder` / `Agent` library API.
- **CLI**: `crab` interactive REPL and `crab -p`, including `settings.json`.
- **ACP**: `crab acp` over stdio, including the `initialize` wire contract.
- **serve**: `crab serve` (the Responses API), which is not the same thing as
  `sandcrab server`.

## Rust composition

`AgentBuilder` is a single-use configuration; `build()` validates it without
opening anything, and the resulting `Agent` is reused for many sessions
([builder.rs](../crates/sandcrab-agent/src/builder.rs),
[builder/session.rs](../crates/sandcrab-agent/src/builder/session.rs)). Shared
clients are `Arc`s. Factories run once per session. Each open gets its own
history, event stream, executor, journal writer and context state.

### Boundaries and ports

`LlmClient` and `ToolExecutor` are the two boundaries around the six ports
(`context`, `store`, `skills`, `engine`, `memory`, `knowledge`). A seventh
capability, skill staging, is optional and separate from the skill source.

| Boundary | Builder method | Default | Shared or per session | Session inputs | Conflict or failure | Source and test |
| --- | --- | --- | --- | --- | --- | --- |
| Model client | `LlmClient` | `AgentBuilder::new(model)` (required) | Shared `Arc` for every session | None | None: the constructor is the only way in | [llm/mod.rs:448](../crates/sandcrab-agent/src/llm/mod.rs), [builder.rs:134](../crates/sandcrab-agent/src/builder.rs) |
| Tool executor | `ToolExecutor` | One of `sandbox(spawner)`, `executor_factory(f)`, `without_tools()` (required) | Per session: the factory runs once per open, the sandbox executor is lazy per open | `ExecutorOptions { session_id, skill_mount }`, not `SessionOptions` | Two choices: `Duplicate("execution")`. `tools(...)` with `without_tools()`: `Conflict("tools")`. `host_owned` isolation: `Conflict` | [engine/exec.rs:110](../crates/sandcrab-agent/src/engine/exec.rs), [builder.rs:169-195,290](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:230-246](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder.rs:53,234,276](../crates/sandcrab-agent/tests/builder.rs) |
| Ownership set | `host_owned(HostOwned)` | `HostOwned::NONE` | Copied into the `Agent`, applied per session | None | `Duplicate("host_owned")` | [host_mode.rs](../crates/sandcrab-agent/src/host_mode.rs), [builder.rs:162](../crates/sandcrab-agent/src/builder.rs) |
| Context policy | `ContextProvider` | `context_factory(f)`; the default is `NativeContextProvider` | Per session: called for each start and resume | None | `Duplicate("context")`. A custom engine without the `context` capability when a factory or limits are set: `Unsupported("context")` | [ports/context.rs:346](../crates/sandcrab-agent/src/ports/context.rs), [builder.rs:238-245](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:228](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder_engine.rs:173](../crates/sandcrab-agent/tests/builder_engine.rs) |
| Session store | `SessionStore` | `session_store(store)` or `file_store(root)`; none, so the session is unsaved | Store shared, one journal writer per session | `SessionOptions::scope(...)`, `authorize_resume(id)` | `Duplicate("sessions")`. Host-owned sessions plus a store: `Conflict("sessions")`. Resume without a store or authorization: `Unauthorized`; scope or provider mismatch: `Incompatible` | [ports/store.rs:97](../crates/sandcrab-agent/src/ports/store.rs), [builder.rs:248-256,293](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:83-112,130-142,169-193](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder.rs:116](../crates/sandcrab-agent/tests/builder.rs) |
| Skill discovery | `SkillSource` | `skill_source(source)`; the default is `FileSkillSource` | Source shared, catalog and index per session | `SessionOptions::skill_scope(SkillScope)` | `Duplicate("skills")`. Host-owned skills plus a source: `Conflict("skills")`. Host-owned skills plus local roots: `OpenError::Scope`. A staged entry outside the authorized catalog: `Scope` | [ports/skills.rs:111,119](../crates/sandcrab-agent/src/ports/skills.rs), [builder.rs:258-262,295-297](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:150-151,195-224](../crates/sandcrab-agent/src/builder/session.rs), [tests/sessions.rs:1717](../crates/sandcrab-agent/tests/sessions.rs) |
| Turn engine | `AgentEngine` | `engine(e)` or `engine_factory(f)`; the native turn loop is the default | Shared for `engine`, per session for `engine_factory` | None | `Duplicate("engine")`. It must use session services; capability mismatches: `Unsupported` | [ports/engine.rs:153-171](../crates/sandcrab-agent/src/ports/engine.rs), [builder.rs:220-235,101-113](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:157-165](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder_engine.rs:79,173](../crates/sandcrab-agent/tests/builder_engine.rs) |
| Memory | `MemoryProvider` | `memory_provider(p)`; the default is `Disabled` | Adapter shared, binding and scope per session | `SessionOptions::memory_scope(MemoryScope)` | `Duplicate("memory")`. Host-owned memory plus a provider: `Conflict("memory")`. Provider without a matching scope, or empty principal: `OpenError::Scope` | [ports/memory.rs:379,424](../crates/sandcrab-agent/src/ports/memory.rs), [ports/mod.rs:156-165](../crates/sandcrab-agent/src/ports/mod.rs), [builder.rs:271-275,313](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:154-156](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder_extensions.rs:82,126](../crates/sandcrab-agent/tests/builder_extensions.rs) |
| Knowledge | `KnowledgeProvider` | `knowledge_provider(p)`; the default is `Disabled` | Adapter shared, binding and scope per session | `SessionOptions::knowledge_scope(KnowledgeScope)` | `Duplicate("knowledge")`. Host-owned knowledge plus a provider: `Conflict("knowledge")`. Missing scope, empty principal or empty collections: `Scope` | [ports/knowledge.rs:363](../crates/sandcrab-agent/src/ports/knowledge.rs), [builder.rs:278-282,314-317](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:154-156](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder_extensions.rs:82,126](../crates/sandcrab-agent/tests/builder_extensions.rs) |
| Skill staging | `SkillStager` | `skill_stager(s)`; none by default | Stager shared, stage and release per session | The catalog from the source and the skill scope | `Duplicate("skill_stager")`. Requires `executor_factory`: `Conflict("skill staging requires executor_factory")`. Host-owned skills plus a stager: `Conflict("skills")` | [ports/skills.rs:167-194](../crates/sandcrab-agent/src/ports/skills.rs), [builder.rs:264-268,298-303](../crates/sandcrab-agent/src/builder.rs), [builder/session.rs:199-224,282-291,353-360](../crates/sandcrab-agent/src/builder/session.rs), [tests/builder.rs:196](../crates/sandcrab-agent/tests/builder.rs) |

Reading the table:

- **Execution is mandatory and exactly one.** `build()` fails with
  `MissingExecution` when none was chosen. `sandbox(spawner)` installs the SDK
  tool catalog and a lazy `SandboxExecutor`; `executor_factory` is trusted
  application code; `without_tools()` disables executor tools while caller
  tools and extension reads stay available ([builder.rs:168-195](../crates/sandcrab-agent/src/builder.rs)).
  A custom executor's isolation is whatever the application implements.
- **`engine_factory` and `context_factory` exist for per-session state.** A
  shared `engine` is one `Arc` for every open; a factory is called at each open
  and its capabilities are checked there, before storage is touched
  ([builder/session.rs:157-165](../crates/sandcrab-agent/src/builder/session.rs)).
  `context_factory` is the only context setter: there is no shared context
  object, and the factory is called for every start and resume
  ([builder.rs:237-245](../crates/sandcrab-agent/src/builder.rs)).
- **Skill staging has an explicit cleanup owner.** `stage` returns the catalog
  it can serve and an optional read-only mount. The opener wraps the mount in a
  `Lease`; the lease is released when the executor closes, and also when an
  open is abandoned or cancelled before that, because `Drop` calls
  `SkillStager::release` ([builder/session.rs:282-291](../crates/sandcrab-agent/src/builder/session.rs)).
  A staged catalog that advertises an entry the authorized catalog does not
  hold fails the open with `Scope`.
- **The executor is wrapped, not exposed.** `SessionExecutor` keeps the
  registered-name allowlist and a model-invented name is answered
  `unknown_tool`, while `dispatch_call` is preserved so a host approval gate
  still runs ([builder/session.rs:293-362](../crates/sandcrab-agent/src/builder/session.rs)).
  When an extension scope is active, `ScopedTools` wraps both the executor and
  the model client for that session ([ports/extensions.rs:76-91](../crates/sandcrab-agent/src/ports/extensions.rs)).
- **Sessions are unsaved until a store is given.** `SessionOptions::scope` is
  the application's authorization boundary (principal, tenant, permissions);
  only its digest is stored. Resume requires `authorize_resume(id)` after the
  application checked the user's access to that id, and the stored scope and
  provider are checked again ([builder/session.rs:81-112,130-142](../crates/sandcrab-agent/src/builder/session.rs)).

## Host-owned features

`HostOwned` is a fixed set of ten names: `isolation`, `browser`, `skills`,
`delegation`, `memory`, `knowledge`, `compaction`, `sessions`, `approvals`,
`mcp` ([host_mode.rs](../crates/sandcrab-agent/src/host_mode.rs)). The set is
parsed from:

| Interface | Where the set comes from | Precedence |
| --- | --- | --- |
| Rust | `AgentBuilder::host_owned` | The call, or `NONE` |
| CLI | `--host-owned` / `SANDCRAB_AGENT_HOST_OWNED` / `settings.json` `host_owned` | Flag, then variable, then settings ([session.rs:2504](../crates/sandcrab-agent/src/session.rs)) |
| ACP | Startup (`--host-owned` / variable; `settings.json` is never read by ACP) plus `initialize` `clientCapabilities._meta.sandcrab.hostOwned` | Monotone union `startup ∪ wire`; `isolation` only from `acp --host-sandbox` ([acp/server.rs:965-1029](../crates/sandcrab-agent/src/acp/server.rs)) |
| serve | Nothing is read | `--host-owned` parses as a global flag but `serve` returns before the settings merge and never calls `startup_owned` ([session.rs:2431-2433,2504](../crates/sandcrab-agent/src/session.rs)) |

In ACP the settled set is echoed in
`agentCapabilities._meta.sandcrab.hostOwned`, alongside
`compactionUpdates` ([acp/server.rs:1050-1068](../crates/sandcrab-agent/src/acp/server.rs)).
Standard ACP capabilities keep their standard meaning; none is overloaded to
mean "the host owns this" ([host-mode.md](design/host-mode.md) §2).

| Feature | Rust | CLI | ACP | serve | Host must supply | Refused on conflict |
| --- | --- | --- | --- | --- | --- | --- |
| `isolation` | **Unsupported**: `build()` refuses it | **Unsupported**: startup refuses it; `--host-sandbox` is an ACP flag only | **Executed** only with `acp --host-sandbox` (in-process `LocalExecutor`); the wire cannot add it | **Unsupported**: parsed, never read | The isolating environment itself; start `crab` inside it | ACP: `--host-owned none` with `--host-sandbox`, a backend, template, network, env or fake executor; wire isolation without startup: `host_mode_violation`. CLI and Rust: any attempt to set it |
| `browser` | **Declared** (stored; the builder renders no prompt and ships no browser tools) | **Suppressed** template browser note; no browser tools ship | **Suppressed** template browser note; no browser tools ship | **Unsupported**: parsed, never read | A browser, if it wants one | None today |
| `skills` | **Suppressed**: no discovery or staging | **Suppressed**: no discovery or staging | **Suppressed**: no discovery or staging | **Unsupported**: parsed, never read | Its own skill index or tools (system prompt, `file_read`, MCP) | Builder: source or stager. Open: local roots. Wire/startup: nothing to refuse beyond that |
| `delegation` | **Declared** | **Declared** | **Declared** (echoed) | **Unsupported**: parsed, never read | Its own delegation tools, if wanted | None: no delegation feature exists |
| `memory` | **Suppressed** when host-owned; **Executed** when a plugin and scope are bound | **Declared**: no adapter exists in the CLI | **Declared** (echoed); **Executed** only when the embedding host injects an adapter and does not claim it | **Unsupported**: parsed, never read | Its own memory tools, or an adapter | Builder: provider plus claim. ACP `initialize`: injected adapter plus claim (`host_mode_conflict`) |
| `knowledge` | **Suppressed** when host-owned; **Executed** when a plugin and scope are bound | **Declared**: no adapter exists in the CLI | **Declared** (echoed); **Executed** only when the embedding host injects an adapter and does not claim it | **Unsupported**: parsed, never read | Its own knowledge tools, or an adapter | Builder: provider plus claim. ACP `initialize`: injected adapter plus claim (`host_mode_conflict`) |
| `compaction` | **Suppressed**: auto, overflow and manual compaction | **Suppressed**: same | **Suppressed**: same, and `/compact` is refused (`host_owned`) | **Unsupported**: parsed, never read; native compaction runs | Compaction and the retry | Builder: limits with a positive `compact_at_pct` (and compaction not already disabled). Startup: explicit `--compact-at N` (`N > 0`) or its variable. Wire: explicit threshold (`host_mode_conflict`) |
| `sessions` | **Suppressed**: no journal | **Suppressed**: no journal; `--resume` / `--continue` refused | **Suppressed**: no journal, `loadSession: false`, no `resume` / `list` / `fork` | **Unsupported**: parsed, never read; serve always journals and resumes | Persistence, listing and authorization | Builder: store. Startup: `--sessions-dir`, `--resume`, `--continue`. Wire: explicit `--sessions-dir` (`host_mode_conflict`) |
| `approvals` | **Declared** | **Declared**: no agent-local approval feature | **Declared**; ACP `session/request_permission` stays **Executed** | **Unsupported**: parsed, never read | The approval policy and UI | None |
| `mcp` | **Declared**: the builder has no MCP port | **Declared**: the CLI has no MCP client | **Declared**; host-passed `mcpServers` stay **Executed** | **Unsupported**: no MCP client in serve | Its MCP servers or tools | None |

The rows for `delegation`, `approvals` and `mcp` are the ones that surprise
readers: in this revision they are names without a local feature to suppress.
`crab` has no subagent tools, no agent-local approval store and no saved-MCP
loading; ACP's permission requests and the host's `mcpServers` run whether or
not the flag is set. A test runs ACP with host-owned `approvals` and keeps
`session/request_permission` and the `# Approvals` prompt section
([host_sandbox.rs:499](../crates/sandcrab-agent/tests/host_sandbox.rs)). The
[host-mode design](design/host-mode.md) describes what these names will do
once their features exist; that is a design, not current behavior.

`browser` is also only a prompt-level suppression: no browser daemon, skill or
tool exists in this revision, so the flag removes the template browser note
([prompt.rs:151](../crates/sandcrab-agent/src/prompt.rs)) and image viewing through
`file_read` stays on.

## Mixed ownership

The ten names are independent fields, and the code that consumes them checks
one feature at a time. These are the four combinations worth knowing.

### Native behavior: the host owns nothing

```rust
let agent = AgentBuilder::new(model.clone())
    .session_store(Arc::new(MemorySessionStore::new()))
    .executor_factory(|_| Arc::new(FakeExecutor::new()))
    .build()?;
let (session, events) = agent.start(SessionOptions::new().scope("team-a")).await?;
```

What runs: the agent owns every feature. Native context and compaction, a
journal, the default skill source (with an empty scope, so nothing is found),
and no memory or knowledge tools because both extensions are `Disabled`
([ports/mod.rs](../crates/sandcrab-agent/src/ports/mod.rs), `ExtensionBindings::default`).
What fails: nothing here. The reusable-agent test covers concurrent sessions,
isolation between them, locked history and resume
([tests/builder.rs:116](../crates/sandcrab-agent/tests/builder.rs)).

### Host-owned skills with native sessions

```rust
let agent = AgentBuilder::new(model)
    .host_owned(HostOwned::NONE.with(HostFeature::Skills))
    .session_store(store)
    .executor_factory(|_| exec)
    .build()?;
```

What runs: the host puts its skill index in `system(...)` or exposes its own
tools; the session still journals and resumes because `sessions` is not owned.
What fails: adding `.skill_source(...)` or `.skill_stager(...)` is
`Conflict("skills")`; passing `SessionOptions::skill_scope(...)` with roots is
`OpenError::Scope` ([builder/session.rs:150-151,195-224](../crates/sandcrab-agent/src/builder/session.rs)).
In ACP the equivalent is `hostOwned: ["skills"]`: nothing is discovered and
nothing is said about skills, while `loadSession` stays true
([tests/acp.rs:3149](../crates/sandcrab-agent/tests/acp.rs)).

### Host-owned sessions plus compaction

```rust
let agent = AgentBuilder::new(model)
    .host_owned(
        HostOwned::NONE
            .with(HostFeature::Sessions)
            .with(HostFeature::Compaction),
    )
    .without_tools()
    .build()?;
```

What runs: no journal is written; the context policy never compacts (no
automatic trigger, no silent overflow compaction, and a manual compaction is
refused with `compaction is owned by the host`). Caller tools and extension
reads still work under `without_tools()`. What fails: `.session_store(...)` or
`.file_store(...)` is `Conflict("sessions")`; `.limits(...)` with a positive
`compact_at_pct` and compaction not already disabled is `Conflict("compaction")`
([builder.rs:291-322](../crates/sandcrab-agent/src/builder.rs), tested in
[tests/builder.rs:53](../crates/sandcrab-agent/tests/builder.rs)). Memory and
knowledge are unaffected: `ExtensionBindings::resolve` reads only those two
fields, and the test asserts host-owned sessions and compaction select neither
extension ([ports/mod.rs](../crates/sandcrab-agent/src/ports/mod.rs)).
In ACP, `hostOwned: ["sessions","compaction"]` gives `loadSession: false`, no
`resume`, and a refused `/compact`
([tests/acp.rs:2808,3225](../crates/sandcrab-agent/tests/acp.rs)).

### Application memory with host knowledge, and the reverse

```rust
let agent = AgentBuilder::new(model)
    .without_tools()
    .host_owned(HostOwned::NONE.with(HostFeature::Knowledge))
    .memory_provider(Arc::new(Preferences))
    .build()?;
let options = SessionOptions::new().memory_scope(MemoryScope::new("alice"));
let (session, events) = agent.start(options).await?;
```

What runs: `memory_recall` is installed because the application bound a memory
adapter and passed a matching scope; `knowledge_search` and `knowledge_read`
are not installed because knowledge is host-owned. The host's knowledge lives
outside the session (its own MCP or caller tools, or text in the system
prompt). What fails: adding `.knowledge_provider(...)` is
`Conflict("knowledge")`, and passing `.knowledge_scope(...)` is
`OpenError::Scope`, because a host-owned binding has no plugin for the scope to
belong to ([builder/session.rs:154-156](../crates/sandcrab-agent/src/builder/session.rs),
[ports/extensions.rs:32-58](../crates/sandcrab-agent/src/ports/extensions.rs)).

The reverse works the same way:

```rust
let agent = AgentBuilder::new(model)
    .without_tools()
    .host_owned(HostOwned::NONE.with(HostFeature::Memory))
    .knowledge_provider(Arc::new(Handbook))
    .build()?;
let options = SessionOptions::new()
    .knowledge_scope(KnowledgeScope::new("alice").with_collections(vec!["handbook".into()]));
```

Why both directions work: ownership is resolved per extension, never as a
group. `ExtensionBindings::resolve` calls `ExtensionBinding::resolve(plugin,
host_owned)` separately for memory and knowledge
([ports/mod.rs:156-165](../crates/sandcrab-agent/src/ports/mod.rs)); the unit tests
`each_extension_is_owned_independently` and
`host_ownership_selects_each_extension_independently` cover all four
plugin/claim combinations, and the integration test runs every ownership
combination and asserts only the selected tool schemas are installed
([tests/builder_extensions.rs:82](../crates/sandcrab-agent/tests/builder_extensions.rs)).
A claim on one name never grants the other.

## Extension query lifecycle

When a memory or knowledge adapter is bound, `ports/extensions.rs` wraps the
session's executor and model client with `ScopedTools`. This is the full path of
one query ([ports/extensions.rs](../crates/sandcrab-agent/src/ports/extensions.rs)).

| Stage | What happens |
| --- | --- |
| Tool names | `memory_recall`, `knowledge_search`, `knowledge_read` are installed only for a bound plugin. |
| Required scope | A plugin must come with a matching scope: memory needs a non-empty principal; knowledge needs a non-empty principal and at least one collection. A scope without a plugin (host-owned or disabled) is refused. |
| Arguments | String arguments are non-empty and at most 4096 bytes. `memory_recall` and `knowledge_search` take exactly one argument (`query`); `knowledge_read` accepts only `source`, `revision` and `anchor`, with `source` required. Anything else is an invalid query. |
| Query limits | `QueryBudget::DEFAULT` is 8 items and 4000 characters per provider answer; each item's text is cut to what is left of the budget, and the whole JSON result is refused above 16 KiB. |
| Provider call | The provider reauthorizes the scope on every call. The model supplies a query or a source reference, never a principal, tenant or credential. A `knowledge_read` whose passage comes from another source or revision is discarded. |
| Cancellation | The call has a 10 second deadline; the turn's cancel token wins over the deadline (`tokio::select!`, biased). |
| Evidence | The model sees a redacted receipt `[private result omitted: <uuid>]`, which is what the journal and event stream hold. The actual text waits in a per-session pending list (at most 32 entries). |
| Delivery | The evidence replaces its receipt in exactly the next live model request, matched by tool-use id and receipt text, then it is consumed. It expires after 60 seconds or on cancellation. |
| Summary | Summary inference never receives the evidence: `send_summary` goes straight to the wrapped client. A unit test asserts a summary skips it and a live request consumes it once. |
| Metering | Pending evidence adds its estimated extra tokens to `pending_input_tokens`, so the context is sized for it, but the evidence is deliberately not handed to compaction. |
| Failure | An invalid query, a deadline, a cancel or a full pending list returns `extension_unavailable` (non-fatal): "Do not assume verification." |

What persists: the receipt, the query as the model wrote it, and anything the
model later quotes from the evidence into its own messages. The raw evidence
text is not journaled, but a model quotation of it is. This is why credentials
and confidential identifiers must not be passed in tool arguments or returned
in provider metadata: treat both the query and the answer as data that can end
up in the session journal ([agent-ports.md](design/agent-ports.md),
[memory.rs](../crates/sandcrab-agent/src/ports/memory.rs)).

## Known limits of this map

- `crab serve` accepts `--host-owned` (it is a global clap argument) but reads
  neither it nor `settings.json` `host_owned`: it returns before the settings
  merge and never calls `startup_owned` or `apply_policy`
  ([session.rs:2431-2433](../crates/sandcrab-agent/src/session.rs),
  [serve/runtime.rs:274](../crates/sandcrab-agent/src/serve/runtime.rs)). The flag
  is silently inert there, including `isolation`, which the CLI and ACP refuse.
- There is no `tests/host_mode.rs` in this revision: the `HostOwned` tests are
  unit tests in [host_mode.rs](../crates/sandcrab-agent/src/host_mode.rs), and the
  transport tests are in [tests/acp.rs](../crates/sandcrab-agent/tests/acp.rs) and
  [tests/host_sandbox.rs](../crates/sandcrab-agent/tests/host_sandbox.rs).
- `browser` suppression is verified by code, not by a dedicated test.
- The `delegation`, `approvals` and `mcp` names have no behavior to test yet;
  they appear in the echoed ACP set and in the parser tests.
