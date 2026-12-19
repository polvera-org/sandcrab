# AgentBuilder for Sandcrab applications

Proposed public Rust API on top of the [implemented ports](../design/agent-ports.md) at `832cd57`. Implement before the [SDK documentation rollout](agent-sdk-positioning.md). Examples below describe the target API.

## Public promise

An application can start with Crab’s defaults, replace any one supported dependency, or compose several independent implementations. Every supplied dependency must be used on its corresponding path or rejected with an actionable error. Adding a provider requires implementing its existing trait and passing an instance or factory. No fork, global registry, dynamic loader or provider-specific branch in the loop.

Borrow the model-first constructor, fluent configuration and final agent value from [Rig’s AgentBuilder example](https://docs.rs/crate/rig/0.47.2/source/README.md). Keep Sandcrab’s own traits, ordered events and session lifecycle. No Rig dependency.

~~~rust
// All examples use application-supplied values. The executor factory creates
// a fresh executor per session with an explicitly selected backend.
let agent = AgentBuilder::new(model)
    .executor_factory(executors)
    .system("Review changes and cite the files you inspected.")
    .build()?;

let (handle, events) = agent.start(SessionOptions::new()).await?;
~~~

~~~rust
// Start with any subset of the overrides below. This example uses all six ports.
let agent = AgentBuilder::new(model)
    .executor_factory(executors)
    .engine(review_engine)
    .session_store(journals)
    .context_factory(|| Box::new(ReviewContext::default()))
    .skill_source(team_skills)
    .memory_provider(preferences)
    .knowledge_provider(handbook)
    .build()?;

let options = SessionOptions::new()
    .skill_scope(authorized_roots)
    .memory_scope(user_memory)
    .knowledge_scope(project_docs);
let (handle, events) = agent.start(options).await?;
~~~

For a memory-only override, add just `.memory_provider(preferences)` to the first builder and supply the authorized memory scope at start. The same pattern applies to knowledge. A future native memory implementation should use this setter and remain opt-in.

## Composition contract

Export `AgentBuilder`, `Agent`, `SessionOptions` and typed errors from `sandcrab-agent`. Use consuming setters, private fields and a concrete, immutable, reusable Agent. Keep trait objects behind the API. Accept shared dependencies as `Arc<dyn Trait>` with ordinary Rust coercion from concrete Arcs. Provide closure-based factories for session-local state. Avoid a generic parameter per port.

| Dependency | Builder entry | Default and ownership |
| --- | --- | --- |
| LlmClient | new(model) | Required shared client. Credentials stay with the client. |
| ToolExecutor | executor_factory | Required execution choice. Offer a native sandbox factory accepting an explicitly configured SDK backend and a deliberate tools-disabled choice. Never infer host execution. |
| AgentEngine | engine | Native loop. Share a stateless engine or accept engine_factory for per-session state. |
| SessionStore | session_store | Unsaved like EngineConfig::new. Offer a file-store convenience constructor with an explicit root. Open one SessionStorage and writer per saved session. |
| ContextProvider | context_factory | Fresh NativeContextProvider. ContextProvider is Send and may hold mutable state. Never share one instance across sessions. |
| SkillSource | skill_source | FileSkillSource over authorized roots only. Empty scope discovers nothing. Pair optional skill_stager with the same catalog revision. |
| MemoryProvider | memory_provider | Disabled. A bound provider enables scoped read-only recall on demand. Retention and forgetting require independent grants and explicit policy. |
| KnowledgeProvider | knowledge_provider | Disabled. A bound provider enables scoped search and read with citations. |

Also expose limits, system instructions, tool definitions, deferred catalog and caller-tool registration. Validate names across all tool sources. Keep RuntimeBackend and SandboxHandle in the execution SDK, composed through the executor factory. Preserve existing MCP, model and sandbox configuration paths. Review each new public dependency against this table when adding a port.

## Build, open and close

1. `build() -> Result<Agent, BuildError>` validates static choices without reading files, starting tasks, opening a sandbox or making requests. Report duplicate registrations, conflicting execution choices, unsupported capability combinations and ownership conflicts by field. Return the same error regardless of setter order. Never silently replace a supplied dependency.
2. `start(options)` creates a fresh session. `resume(id, options)` reauthorizes access and locks the existing journal. Both return the existing EngineHandle and Events pair. Keep principal, tenant, collections, roots and workspace grants session-local and supplied by trusted application code. Validate effective ownership, required scopes and tool conflicts before invoking factories. Require explicit authorization for resume, including the journal’s scope. Reject unauthorized or incompatible recovery before exposing history.
3. Resolve services once per session. Open storage, restore usage and history, discover skills, prepare the catalog and preamble, create session-local context and executor, then start the existing session task. Preserve lazy sandbox creation. Roll back acquired resources in reverse order on error or cancellation. Test a subsequent open of the same journal.
4. Keep one owner of history, ordered events, completed-step acknowledgements, budget accounting and terminal outcome. Close pending calls, release the writer, cancel provider work and stop session-owned execution on shutdown. Closing one session must leave siblings and shared clients usable. Never serialize providers, credentials or trait objects into a journal.

## Make substitutions effective

[engine::start](../../crates/sandcrab-agent/src/engine/mod.rs) currently chooses defaults through private start_with. [EngineServices and TurnCx](../../crates/sandcrab-agent/src/ports/engine.rs) cover only part of assembly. Keep start_with internal. Introduce one resolved session assembly path shared by the builder and existing front ends. Preserve engine::start(cfg), existing public struct literals, CLI defaults, wire formats and old journals.

**Custom engines.** Today TurnCx exposes history and supervised operations while the native loop has privileged turn access. Extract a narrow, lifetime-bound facade for preparing a request, running budgeted model inference, dispatching validated tools, waiting for caller results and submitting completed steps. Reuse native policies for cancellation, approvals, timeouts, result caps and usage. Route the native loop through the same operations incrementally. Never hand out the writer, mutable history, raw sandbox or event sender. Audit public emit paths for forged terminal events. In-process Rust providers are trusted code. The facade governs operations performed through Sandcrab.

Check EngineCapabilities for context, caller tools and steering. Add compatible capability negotiation for additional services where required, with conservative defaults for existing engines. Fail unsupported explicit combinations before side effects. Verify actual calls with spies. A scripted engine that only emits text cannot prove service composition.

**Context, storage and skills.** Pass the selected context to sizing, request preparation and compaction. The session still validates revisions and journals accepted changes. Route create, resume and replay through the selected store. Route discovery, resource reads, optional staging and resume comparisons through the selected skill catalog. Test with native filesystem access unavailable.

**Extensions.** Reuse [ExtensionBindings::resolve](../../crates/sandcrab-agent/src/ports/mod.rs). Registration must reach the live tool catalog and dispatch path. Execute provider calls in the agent process with bounded QueryBudget, deadlines and cancellation. Keep memory recall and knowledge search/read independent. Pass only host-authorized scopes, recheck every read, retain citation metadata and treat retrieved text as untrusted. Keep sensitive results transient with protocol-valid redacted replay records. Follow the [extension rules](../agent-ports.md#wiring-the-optional-extensions) for optional enrichment, idempotent writes and denial handling. Disable automatic recall and writes by default. Disabled extensions add zero schemas, prompt bytes or network requests.

**Host ownership.** Accept typed HostOwned configuration and reuse [host-mode semantics](../design/host-mode.md). Reject local store plus host sessions, local skills plus host skills, and plugin plus host ownership of the same extension. Host compaction suppresses compaction while retaining context sizing. Reject incompatible compaction settings. Keep host tools separate from provider registration. Preserve ACP-only host isolation and existing credential warnings. An injected executor is application code with its own trust boundary. Never advertise sandbox guarantees for arbitrary executors.

## Implementation sequence and release tests

1. **Public skeleton.** Add the builder, Agent, options, validation errors and native assembly. Compile an external example with public imports only. Compare a scripted native turn with engine::start for event order, usage, tool results and terminal outcome.
2. **Session services.** Inject store, skills, context and executor factories. Demonstrate independent substitution, concurrent sessions for different principals, resume, failed startup cleanup and cancellation. Verify custom store recovery without native files.
3. **Engine services.** Add the supervised facade. Implement an external test engine that uses the injected model, context and executor and journals a completed step. Exercise caller tools, failed writes, cancellation and capability rejection.
4. **Optional providers.** Wire scoped on-demand tools. Test all nine disabled, provider and host-owned pairings for memory and knowledge, plus conflicts in both setter orders. Exercise revoked access, oversized results, timeout, citation preservation, redaction and no implicit writes. Keep an offline memory-only example.
5. **Front ends.** Move CLI, ACP and serve onto shared resolution without changing transport policy. Preserve their distinct defaults. Test legacy sessions, host-mode negotiation, provider migration and event replay. Keep the lower-level entry point for existing embedders.
6. **Release gate.** Run a public integration test for each table row with only that dependency changed, then one mixed test using distinct spies for every row. Assert each selected implementation receives the expected call and the displaced default receives none. Include a negative test for every unsupported combination. Run workspace tests, formatting, Clippy, rustdoc and the agent prefix-budget checks. Publish the examples and compatibility matrix with the SDK rollout.

The proof of completion is a downstream Rust application that replaces any supported provider without touching Sandcrab source, then changes its choices for a second agent in the same process without cross-session leakage.
