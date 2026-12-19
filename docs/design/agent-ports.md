# Agent runtime ports, as built

The design behind this document is [the agent-ports plan](../agent-ports.md). This page records
what was built in `crates/sandcrab-agent`, where each boundary lives, and what is still native.

## Module map

| Port | Definition | Native adapter |
| :--- | :--- | :--- |
| `SessionStore` | `src/ports/store.rs` | `FileSessionStore` over `src/store.rs`; `MemorySessionStore` for tests |
| `SkillSource` | `src/ports/skills.rs` | `FileSkillSource` over `src/skills.rs`; `FakeSkillSource`; `SkillStager` for the CLI's user skills |
| `ContextProvider` | `src/ports/context.rs` | `NativeContextProvider` over `engine/{history,context,compact}.rs` |
| `AgentEngine` | `src/ports/engine.rs` | The existing turn loop, dispatched through the seam; a scripted engine proves substitution |
| `MemoryProvider` | `src/ports/memory.rs` | External plugin or host only; fakes in tests |
| `KnowledgeProvider` | `src/ports/knowledge.rs` | External plugin or host only; fakes in tests |

`SessionStorage` (`engine/mod.rs`) pairs one `SessionStore` with its single `JournalWriter`, so a
writer can never be handed a history it did not come from. `EngineConfig::store` holds it; the
HTTP response receipts stay in `serve/replay.rs` and join the event stream by session id and
sequence numbers.

The public `AgentBuilder` assembles dependencies for an application.
`engine::start` remains the low-level entry. It delegates to a crate-private `start_with(cfg,
EngineServices)`, so CLI, ACP and HTTP share one assembly path and no public configuration
literal gained a required field. `EngineServices` carries the optional engine and context
provider; the defaults are the native loop and `NativeContextProvider`.

## Embedding a session

Use `sandcrab_agent::{AgentBuilder, SessionOptions}` in an application.
The builder takes a shared `Arc<dyn LlmClient>`. Choose one execution mode.

- `sandbox(spawner)` creates a lazy SDK executor with the built-in tool catalog. The application
  supplies a `SandboxSpawner` with an explicit backend and workspace policy.
- `executor_factory(factory)` calls trusted application code once per session. Register its
  schemas with `tools` or `deferred_tool`. The executor decides which actions require approval.
  A staged skill mount must be attached read-only by this factory.
- `without_tools()` disables executor tools. Caller tools and extension reads are independent.
  Answer `ToolCallWaiting` for each `caller_tool` via the session handle.

The [builder module](../../crates/sandcrab-agent/src/builder.rs) has a runnable example.
`build()` checks registrations and host ownership without opening a session. Start with
`agent.start(SessionOptions::new()).await`. A session gets its own engine state, executor,
journal writer and context. Use `engine_factory` for mutable engines, `engine` for a shared
engine and `context_factory` for a fresh context provider. A custom `SkillSource` owns its
discovery policy. The default reads only explicitly granted roots. To stage a catalog,
implement `SkillStager` including cleanup in `release`.

Sessions are unsaved until you supply `session_store` or `file_store`. For a multi-user store,
set a stable `SessionOptions::scope` key covering the application principal, tenant and
workspace permissions. The journal's embedded session spec contains a digest of that key
and the provider scopes and skill roots. Keep builder journals in a dedicated store.
On resume, check your application's authorization for the session ID first. Then pass
`agent.resume(id, options.authorize_resume(id)).await` with fresh grants. This acknowledgement
records the caller's decision. The host performs access control. The builder also checks
the locked journal's scope and model provider before returning history. Wait for `Closed`
before reopening. The [session tests](../../crates/sandcrab-agent/tests/builder.rs) demonstrate
concurrent sessions, failed opens and replay.

### Optional reads

Attach `memory_provider` and pass `memory_scope` to enable `memory_recall`. Attach
`knowledge_provider` and pass `knowledge_scope` with authorized collections to enable
`knowledge_search` and `knowledge_read`. The [offline example](../../crates/sandcrab-agent/examples/memory_provider.rs)
uses a scripted model. Neither registration grants write access. No long-term store ships here.

Providers must enforce access on each call. Lookups run on the host with a ten-second timeout.
Results are untrusted. A successful lookup puts a receipt in history and supplies the bounded
evidence to the next ordinary model request once, expiring after 60 seconds or cancellation.
A new request after a failed send, a replay or a resume needs a fresh lookup. Summary inference
receives the receipt. Tool queries and model-generated text can still be journaled, including
anything the model quotes. Keep credentials and confidential identifiers out of tool arguments.

## Ownership rules

- The session task is the only writer of the journal and the event log. A `ContextProvider`
  proposes a replacement; the session validates the revision it was prepared on, journals it,
  then swaps the view. A provider never emits events or calls tools.
- `TurnCx` (`ports/engine.rs`) gives an engine the validated path only: turn input, stop token,
  the emitter (sequence numbers stay the session's), the shared pending caller calls, read-only
  history, and caller-tool waiting. Native and custom engines use `TurnCx::step` for one
  supervised round. This operation prepares context, runs budgeted inference, dispatches
  tools and acknowledges intermediate journal records. The engine decides when to run
  another round. Inspect `step_history()` between rounds and return the terminal result
  unchanged when `step()` returns `Some`. The session has already accounted for its usage.
  See the [external engine test](../../crates/sandcrab-agent/tests/builder_engine.rs).
  A builder-supplied engine must declare `uses_session_services()` and support the
  capabilities selected by the application.
  The facade exposes no store, executor or raw event access. The
  session emits exactly one terminal event even if an engine panics, is cancelled or drops.
- `MemoryProvider` and `KnowledgeProvider` are scope-bound in trusted host code. A model supplies
  a query or a source reference, never a principal, tenant or credential. Knowledge text is
  untrusted data: a source can say something without granting permission to execute it.
- Optional extensions are selected independently per capability: `Disabled` (the default, no
  prompt bytes, tool schemas or calls), `Plugin(adapter)`, or `HostOwned`. A plugin plus a host
  claim on the same extension is a conflict, refused before work starts. `host_owned.memory` and
  the new `host_owned.knowledge` suppress local hooks and tools for that extension only; host
  ownership of sessions or compaction selects neither. An absent flag never grants consent.

## What stays native

- Compaction planning and transforms are behind `ContextProvider`, but the summary inference
  itself is still sent by the session, under the session's budget and retry/clip policy.
- The native turn loop runs inside the session task, behind `NativeAgentEngine`. The
  `AgentEngine` seam, supervision (single terminal event, force/cancel deadline) and a
  scripted-engine test are in place.
- The journal service (`engine/journal.rs`) is split out of the turn state: it owns the one
  writer, its background flush and the failed-write latch, so the session task can record
  completed steps while the turn future holds the rest of the session. `CompletedStep`s go
  through the bounded queue (`ports/engine.rs`, capacity 8) and the native loop waits for
  each `StepAck` before its next model request; the session services the queue while the
  turn runs and drops it on a hard cancel, which cancels pending acknowledgements. Ordinary
  steps stay buffered (write now, flush off the task); turn, reset, title and end records
  stay durable, and activations (compaction records) keep their inline flush path.
- `skills.rs` keeps the prompt-facing rendering and resume comparison; the port covers discovery.
  The CLI's staging of user skills is a separate `SkillStager` capability tied to the catalog
  revision.

## Public API notes

- `EngineConfig::store` changed from `Option<SessionWriter>` to `Option<SessionStorage>`.
  `SessionStorage::{new, create, resume_locked, resume, resume_loaded}` build it.
- `HostOwned` gained `knowledge` (host feature name `knowledge`), echoed in ACP `initialize`.

## Verification

`cargo test -p sandcrab-agent --lib`, the `engine`, `agent_loop`, `sessions`, `serve`, `acp` and
`limits` integration targets, `cargo clippy -p sandcrab-agent --all-targets -- -D warnings`,
`cargo fmt --all -- --check`, and the `sandcrab-bench` prefix-budget tests all pass.
