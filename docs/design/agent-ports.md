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

`engine::start` is the public entry. It delegates to a crate-private `start_with(cfg,
EngineServices)`, so CLI, ACP and HTTP share one assembly path and no public configuration
literal gained a required field. `EngineServices` carries the optional engine and context
provider; the defaults are the native loop and `NativeContextProvider`.

## Ownership rules

- The session task is the only writer of the journal and the event log. A `ContextProvider`
  proposes a replacement; the session validates the revision it was prepared on, journals it,
  then swaps the view. A provider never emits events or calls tools.
- `TurnCx` (`ports/engine.rs`) gives an engine the validated path only: turn input, stop token,
  the emitter (sequence numbers stay the session's), the shared pending caller calls, read-only
  history, and caller-tool waiting. It exposes no store, executor or raw event access. The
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
- The native turn loop still runs inside the session task. The `AgentEngine` seam, supervision
  (single terminal event, force/cancel deadline) and a scripted-engine test are in place;
  moving the loop itself behind `NativeAgentEngine` and acknowledging completed steps through a
  bounded queue remain incremental follow-ups.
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
