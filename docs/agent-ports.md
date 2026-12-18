# Sandcrab agent architecture — four native ports and two optional extensions

Implementation plan · proposed · 2026-12-18

Keep the session as Sandcrab’s unit of ownership. Sandcrab owns efficient session continuity, including recovery, token budgeting and compaction. Ship native adapters for the first four ports. Implementers supply cross-session memory and external knowledge independently through plugins or the embedding host. Use test doubles to prove the boundaries work.

The companion [background compaction plan](background-compaction.md) builds on the storage and context ports. It can start once those two boundaries are tested. It does not depend on a second engine.

## Starting point

This plan follows the [agent guide](sandcrab-agent.md) and the Rust tree at `e4a5c24`. When implementing on a branch containing `330d30b`, include the provider migration records added to the journal and use the current binary names. Preserve both generations of fixtures.

Today [engine::start](../crates/sandcrab-agent/src/engine/mod.rs) starts a task with a command channel, ordered events, a conversation and an executor. [Session](../crates/sandcrab-agent/src/engine/turn.rs) also writes the journal, prepares model input, runs compaction and executes the loop. The public handle is already a useful boundary. Keep it.

~~~text
CLI / ACP / Responses HTTP
         |
   session assembly  ---- optional MemoryProvider and KnowledgeProvider bindings
         |           ---- SkillSource (authorized index and resources)
         |
   EngineHandle  ---- Op in / Events out
         |
   session task  ---- SessionStore (exclusive writer, load and replay)
         |
   AgentEngine   ---- ContextProvider (request view and proposed updates)
         |       ---- LlmClient
         |       ---- ToolExecutor and caller tools
         |
   completed steps return to the session task for recording
~~~

All six port definitions belong in `sandcrab-agent`. Leave `sandcrab-core`, backend selection, the guest protocol and sandbox lifetime rules alone. No runtime plugin loader, new daemon, SDK dependency or external agent framework is needed.

## Contract boundaries

The signatures below describe responsibilities. Choose the smallest Rust types that fit the existing crate. Keep traits usable through trait objects. Reuse the crate’s async conventions, error types, cancellation and event payloads. Keep wire DTOs and file handles inside adapters.

| Port | Lifetime | Native implementation | Replace it to change |
|---|---|---|---|
| AgentEngine | One per session | Existing Rust turn loop | How model steps and tool rounds are orchestrated |
| SessionStore | One service per storage root, one writer per live session | Existing filesystem journal and event log | Persistence, recovery and replay |
| ContextProvider | One per session | Current history, meter and compaction policy | What history reaches inference and when it changes |
| SkillSource | Bound to authorized roots at session setup | Existing filesystem discovery | How the index and readable resources are obtained |
| MemoryProvider | Optional, scoped to the authorized principal | External plugin or host only | Recall learned information across sessions |
| KnowledgeProvider | Optional, scoped to permitted collections | External plugin or host only | Search and read attributable sources |

### 1. SessionStore

Start with [store.rs](../crates/sandcrab-agent/src/store.rs), [session.rs](../crates/sandcrab-agent/src/session.rs) and [HTTP replay](../crates/sandcrab-agent/src/serve/replay.rs). Identify every direct writer, including title changes and event recording. Distinguish the conversation journal from the event stream and HTTP response receipts.

- `create` and `resume_locked` return a loaded state and exclusive writer together. A caller cannot pair an unrelated history with a writer. Preserve lazy file creation and lock ownership until close.
- The writer accepts logical step, turn, title, reset and later context-activation records. Keep the existing base plus replacement suffix encoding in the file adapter. Preserve usage, timings, tool results, provider transitions and recovery from a partial final line. Corruption in a complete record remains an error.
- Separate accepted writes from durable flushes. Keep ordinary steps on the existing buffered path. Provide a flush barrier for activations and shutdown. Keep sync tasks, paths, mutexes and descriptors private. Never await inference or external tools while holding a journal lock.
- Provide read operations for summary, list, event replay after a sequence number and deletion. Preserve active-session exclusion. Keep HTTP receipt lookup in the HTTP adapter and join it to events by stable identifiers. Do not treat replay as permission to run tools again.
- With host-owned sessions, skip local writer creation, indexing and local resume. Express this as an absent capability. A failing configured writer must still follow the existing error and notice policy.

**Done when** the current file adapter reads old journals unchanged, and an in-memory test store can resume a session through the same assembly path. Test concurrent resume, truncated tails, failed flush, live title edits, event gaps, reset, provider migration where supported and shutdown. Verify host ownership leaves no session files.

### 2. SkillSource

Wrap [skills.rs](../crates/sandcrab-agent/src/skills.rs) at discovery time. Front ends decide what a session may see. The adapter receives only the approved roots and guest path mapping.

1. Define `discover(scope) -> SkillCatalog`. Include stable identity, displayed name, short description, guest-visible location, revision or digest and bounded diagnostics. Preserve current ordering, precedence, duplicate handling and size limits. Keep host paths out of the model-facing catalog.
2. Reuse the current bounded header parser, safe directory traversal, snapshot digest and mount setup. Keep source bytes and mount lifetimes tied to the selected revision. If staging fails, omit or reject that entry according to existing policy. Never advertise an inaccessible path.
3. Render the short index in the first user message. Keep the current `file_read` path for loading the body. Preserve existing resume updates, removals and reset behavior. No new fixed tool definitions or system text.
4. With host-owned skills, skip discovery and staging entirely. ACP may inspect only the explicitly authorized session roots. Never add the local user directory implicitly. If a future source needs staging, give it a session-owned read-only location and release only its own resources.

**Done when** a fake catalog and filesystem catalog produce the same prompt blocks. Test unchanged resume, replacement, removal, duplicate names, unsafe links, FIFOs, missing mounts, empty roots, host ownership and two concurrent sessions with different permissions. Retain the fixed-prefix budget check.

### 3. ContextProvider

Extract the decision points in `Session::before_request`, manual compaction, overflow recovery and request construction. Reuse [history](../crates/sandcrab-agent/src/engine/history.rs), [metering](../crates/sandcrab-agent/src/engine/context.rs) and [compaction](../crates/sandcrab-agent/src/engine/compact.rs).

| Operation | Contract |
|---|---|
| `on_append` | Receive immutable completed groups and their stable positions. No mutation of canonical history. |
| `prepare` | Given a revision, model limits, overhead and reason, return an unchanged view, a proposed replacement or an explicit inability to fit. |
| `on_usage` | Learn actual provider sizing and overflow for the relevant model. Keep accounting in the session. |
| `on_commit`, `reset`, `close` | Adopt acknowledged changes, invalidate obsolete work and release resources. |

The session is the only writer. It validates coverage and revision, records an accepted proposal, then exposes the new view. An adapter cannot publish events, call tools or grant itself memory access. Its optional summarizer gets a bounded inference capability. Count every inference against the configured budget.

First port the existing synchronous behavior exactly. Keep project instructions, skill updates, linked calls and results, image handling, reasoning validity and cache boundaries intact. Host-owned compaction disables local transformations, including on overflow. Check capacity and report the existing host-facing failure. Host-owned sessions alone do not disable local context management.

**Done when** captured requests remain equivalent across ordinary turns, automatic and manual compaction, retries, reset, resume and overflow. A test provider must be able to change the next actual model request without changing stored user messages or tool execution.

### 4. AgentEngine

Keep the public `engine::start(cfg) -> (EngineHandle, Events)` entry point. Introduce an internal `start_with` that accepts assembled services. Avoid adding required fields to public configuration literals. Route [CLI](../crates/sandcrab-agent/src/session.rs), [ACP](../crates/sandcrab-agent/src/acp/server.rs) and [HTTP](../crates/sandcrab-agent/src/serve/runtime.rs) through the same defaults.

- Keep the session task responsible for admission, subscriptions, sequence numbers, caller-result routing, persistence and terminal delivery. It must continue servicing cancellation, shutdown and caller replies while a turn awaits work.
- Give the engine one exclusive turn at a time. A proposed `run_turn(input, services, stop) -> TurnResult` takes prompt or continuation, bounded inference, tool dispatch, context access and a channel for completed steps. The engine can be stateful for a session. It cannot open a journal or construct a sandbox backend.
- Move the existing loop behind `NativeAgentEngine` incrementally. Preserve the model retry owner, budget checks, deferred-tool validation, caller waiting map, concurrent tool scheduling and ordered results. An external engine must use the same validated dispatch path.
- A completed step is acknowledged once by the session task. Bound the queue and cancel pending acknowledgements on close. Preserve journal-before-terminal ordering. Return the existing outcome, including in-flight work. Ensure exactly one terminal event even on panic, cancellation or a dropped channel.
- Reject unsupported capabilities before a turn has side effects. Never switch engines or replay a partially executed mutation mid-turn. Choose the engine when opening the session.

**Done when** a scripted engine can drive a prompt, caller-tool wait, response, cancellation and terminal event through the public handle without a real model or sandbox. CLI, ACP and HTTP retain their existing event and replay semantics.

### 5. MemoryProvider

**Proposed. Disabled by default.** A memory answers questions such as “Which test runner does this user prefer?” It can be inferred, stale or contradicted. Treat it as a lead. The current user can correct it.

- Start with read-only `recall(scope, query, budget, cancel) -> MemoryHit[]`. Return bounded text, opaque IDs and available provenance or timestamps. Keep ranking and conflict resolution with the provider.
- Make `retain(scope, eligible_event, idempotency_key)` and `forget(scope, memory_id)` separately authorized optional capabilities. A read-only integration must work without them. Explicit retention policy determines eligible, redacted data after a committed turn. Never export the whole journal, observations or rolling summary automatically.
- Use a stable committed event identity for retries. Replay and resume must not repeat writes. If the provider cannot deduplicate an ambiguous write, report the uncertainty instead of retrying blindly. Report deletion failures and unsupported operations honestly. Resetting a session has no external deletion semantics.

A Hindsight integration could implement this port. Its bank identifiers, credentials and retention policy stay in the adapter. Sandcrab supplies no long-term memory database.

### 6. KnowledgeProvider

**Proposed. Disabled by default.** Knowledge answers “What does the current project handbook say about running tests?” The important property is that the implementer can locate and verify the source. A memory about a document cannot stand in for reading it.

| Operation | Expected behavior |
|---|---|
| `search(scope, query, budget, cancel)` | Return ranked excerpts with provider-scoped source IDs, safe display titles and available locators, revisions and section anchors. |
| `read(scope, source_ref, range, budget, cancel)` | Recheck access and return a bounded passage with its actual source and revision. Report changed or unavailable sources when a requested revision cannot be served. |

Prefer explicit on-demand tools for knowledge. Keep citation metadata tied to the passage through tool rendering. Never invent a stable revision or expose private URLs as citations. Treat retrieved text as untrusted data. A source can establish what a document says without granting permission to execute instructions inside it.

Leave ingestion, indexing, embedding, document management, access policy and version storage to implementers. A single plugin may implement both ports. A handbook integration need not support personal memory, and a memory integration need not emulate a document store.

### Wiring the optional extensions

1. At session assembly, select **disabled**, **plugin** or **host-owned** independently for each capability. Start with injected Rust adapters or host-supplied tools. Keep the native four-port path functional offline, with no extra prompt bytes, tool schemas or network calls when disabled.
2. Today `host_owned.memory` is accepted and echoed. Make it suppress local memory hooks and tools. Introduce a separate optional `knowledge` ownership flag through the existing host-mode negotiation. Update CLI settings, ACP feature validation and the guide together. Older hosts can keep using caller tools without negotiating a new flag. Never infer consent to send data from a missing flag. Reject conflicting bindings before work starts.
3. Bind scope, credentials and allowed operations in trusted host code. A model supplies a query or source reference, never an arbitrary principal, tenant or credential. Reauthorize every operation, including cached reads. Do not retry denials with wider scope. Route provider tools through existing discovery, validation, approval, cancellation and result caps.
4. Allow opt-in recall at turn entry. Hand bounded results to request preparation as transient user-level evidence after the stable prefix. Keep them out of the canonical transcript, journal, observer and consolidator. For sensitive tool results that would normally enter history, persist a safe reference and a protocol-valid result placeholder. Reauthorize before rehydration. Do not promise retroactive removal of text the model has already repeated.
5. On optional lookup timeout, proceed without enrichment and record the failure. If the task explicitly requires verification, surface unavailable evidence. A failed retention call must not replay the agent turn. Host ownership of either extension leaves session journaling and compaction independently configurable.

**Done when** fake providers pass tests for each ownership combination, including plugin memory with host knowledge and the reverse. Cover cross-principal isolation, revocation between search and read, changed revisions, dropped connections, repeated receipt replay, prompt injection, budget exhaustion and no automatic export. Verify a combined plugin cannot perform a write through a read-only binding.

## Delivery and verification

| Change | Review boundary | Regression gate |
|---|---|---|
| 1 | Capture native behavior before extraction | Golden event order, request bytes, journal fixtures and tool-effect counts |
| 2 | Wrap storage, then route resume and replay | File and memory test adapters pass the same recovery suite |
| 3 | Wrap skill discovery and front-end selection | Catalog parity, host-mode isolation and prefix budget |
| 4 | Extract context preparation with current policy | No default prompt, token accounting or compaction changes |
| 5 | Split session supervision from native turns | Scripted substitution, caller races, backpressure and close tests |
| 6 | Add optional memory and knowledge bindings with fake adapters | Ownership matrix, provenance, isolation and cost limits |
| 7 | Remove bypasses and document ownership | All front ends use shared assembly and no direct adapter construction leaks into the loop |

Run `cargo test -p sandcrab-agent --lib` and the relevant integration targets with `cargo test -p sandcrab-agent --test engine --test agent_loop --test sessions --test serve --test acp --test limits`. Use existing local fixtures. Run backend-specific tests on their supported hosts. Check formatting, lint and the existing CI prefix budget. Compare effects and normalized events, excluding volatile timestamps and IDs. Run each fake independently with the other ports at their defaults.

Keep the default construction path available through the migration. Roll back a single extraction by restoring its native wiring. None of these steps requires a journal migration. Introduce the versioned memory record only with the companion feature. Document any unavoidable public API change before merging it.
