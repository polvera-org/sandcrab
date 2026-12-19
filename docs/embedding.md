# Embedding the agent in Rust

`sandcrab-agent` is the Rust agent library behind `crab`. An application composes it once
with `AgentBuilder`, then opens as many sessions as it needs: each session is an ordered
conversation with its own history, tools and context policy, and the application stays in
charge of the model client, the tool execution and whatever services it already has.

This tutorial walks the offline example
[`crates/sandcrab-agent/examples/review_session.rs`](../crates/sandcrab-agent/examples/review_session.rs)
in execution order, then replaces one dependency at a time. The example is a code-review
application: the agent inspects a change, consults a review policy and returns a
recommendation, and the application answers an `issue_lookup` caller tool.

This page describes the code on the 0.5.2 line, where `AgentBuilder` lives in
`sandcrab-agent` (it is not in v0.5.1 and not in a published crate). The complete
provider matrix is [ownership.md](ownership.md); journal, survival and context semantics
are [sessions.md](sessions.md).

## Prerequisites

- A stable Rust toolchain. The workspace declares `edition = "2024"` and
  `rust-version = "1.89"` (`Cargo.toml`); `rust-toolchain.toml` pins `stable`.
- A checkout of this repository at a revision where `AgentBuilder` exists.
- Nothing else for the offline example: no model API key, no sandbox, no Docker and no
  network. The example uses a scripted model and an in-process store.

### Dependency source

`AgentBuilder` is not in a published crate today. The only source that resolves it is this
checkout: v0.5.1 predates it, and no `sandcrab-*` crate is on crates.io. v0.5.2 is the
release line, and these docs deploy after it releases, so the crates.io line is marked
unverifiable until publication.

| Source | `Cargo.toml` line | Status |
| --- | --- | --- |
| Path | `sandcrab-agent = { path = "crates/sandcrab-agent" }` | Verified in this checkout |
| Git | `sandcrab-agent = { git = "https://github.com/polvera-org/sandcrab", branch = "epic/sandcrab-molting" }` | Usable once the branch carrying the builder is pushed |
| crates.io | `sandcrab-agent = "0.5.2"` | **Unverifiable until 0.5.2 is published** |

To add the library to your own application today, use the path form against a checkout, or
the git form once the branch is available. Inside the checkout, the example below needs no
dependency line: workspace members resolve each other.

### Run the example

```sh
cargo run -p sandcrab-agent --example review_session
```

Expected result: exit code 0 and one line, with a generated session id:

```text
session 20261218-222251-329354: first turn answered one caller lookup; the resumed turn reused it.
```

The example asserts what it prints: the first turn answered exactly one caller lookup,
and the resumed turn answered none. Its source is the authoritative version of every
excerpt below.

## First session

The code in this section is from `review_session.rs`, in the order it runs.

### 1. The scripted model

```rust
let model = Arc::new(ScriptedLlm::new(vec![
    reply(
        vec![tool_use("call-1", "issue_lookup", json!({"issue": 151}))],
        "tool_use",
    ),
    reply(
        vec![text(
            "Issue 151 is open and needs two approvals. Recommendation: request changes \
             until the second approval is recorded.",
        )],
        "end_turn",
    ),
    reply(
        vec![text(
            "Resumed with the earlier context: issue 151 is still open, so keep requesting \
             changes.",
        )],
        "end_turn",
    ),
]));
```

`ScriptedLlm` is a canned `LlmClient`: two replies for the first turn (a lookup, then the
recommendation) and one for the resumed turn. It is what makes the example offline. A real
application passes a provider client instead; `LlmClient` is the only model boundary.

### 2. The store

```rust
let store = Arc::new(MemorySessionStore::new());
```

The store keeps the journal (the exact API messages per session). `MemorySessionStore`
lives in this process only; [Replace a provider](#replace-a-provider) shows a file store.

### 3. Build once

```rust
let agent = AgentBuilder::new(model)
    .system(
        "You review changes. Check the linked issue, apply the team review policy and \
         recommend an action.",
    )
    .without_tools()
    .caller_tool(issue_lookup_tool())
    .session_store(store.clone())
    .build()?;
```

`build()` is synchronous: it validates the configuration and opens nothing. The result,
`Agent`, is reused for every session. `without_tools()` is one of the three execution
choices (with `sandbox(spawner)` and `executor_factory(factory)`); it disables executor
tools, while caller tools and provider reads stay available. `build()` can fail with
`BuildError`: `MissingExecution` (no execution choice), `Duplicate(name)` (the same setter
twice), `Conflict(name)` (for example host-owned memory plus a memory provider, or
`.tools(...)` with `without_tools()`), `InvalidTool` / `ToolName` (a malformed or duplicate
tool definition) or `Unsupported` (a custom engine without a selected capability).

### 4. Open a session

```rust
// Start: one build, one stable application scope.
let (handle, mut events) = agent.start(SessionOptions::new().scope(SCOPE)).await?;
let id = handle.session().to_owned();
handle.prompt("Review PR 42 against the policy and check issue 151.")?;
```

`start` returns an `EngineHandle` (operations in) and `Events` (ordered events out).
`SessionOptions::scope` is the application's authorization boundary, covering principal,
tenant and permissions; only its digest is stored in the journal. Use a distinct key for
distinct grants.

### 5. Consume events

The example wraps the event stream in a timeout so a stuck caller loop fails visibly
instead of hanging:

```rust
async fn next(events: &mut Events) -> EventKind {
    tokio::time::timeout(STEP_TIMEOUT, events.recv())
        .await
        .expect("timed out waiting for an engine event: the caller loop is stuck")
        .expect("the event stream ended before the session closed")
        .kind
}
```

Events carry a gapless sequence number and arrive in order. `run_turn` loops until the
turn's terminal event, answering caller waits (see [Caller tools](#caller-tools)) and
asserting the outcome:

```rust
EventKind::TurnFinished { outcome, .. } => {
    assert_eq!(outcome, TurnOutcome::Done, "the turn failed: {outcome:?}");
    return lookups;
}
```

The loop also panics on `EventKind::Error { message }`, which reports a failed model
request, a rejected operation or a failed journal write.

### 6. Read the history

```rust
let history = handle.history().await?;
assert!(
    json!(history).to_string().contains("two approvals"),
    "the caller's answer reached the conversation"
);
```

`history()` returns a copy of the conversation between turns. It is how the application
checks what the model actually saw.

### 7. Close and wait

```rust
async fn close_and_wait(handle: &EngineHandle, events: &mut Events) {
    handle.close().expect("the session is still open");
    loop {
        match next(events).await {
            EventKind::Closed { .. } => return,
            EventKind::Error { message } => panic!("engine error while closing: {message}"),
            _ => {}
        }
    }
}
```

### What is shared across opens, and what is per session

| Shared by every open of one `Agent` | Created again for each `start` / `resume` |
| --- | --- |
| The model client (`Arc<dyn LlmClient>`) | History and event stream |
| The store object (one journal per session inside it) | Executor: the factory runs once per open; `sandbox(spawner)` is lazy per open |
| The system prompt, caller tool definitions, ownership set and limits | Journal writer |
| | Context provider: `context_factory` is called for each start and resume |
| | Engine, when `engine_factory` is used (a shared `engine` is one `Arc` for all opens) |
| | Extension bindings and scopes (memory, knowledge), skill catalog and staging lease |

A shared client must be safe for concurrent sessions; a factory must return fresh state,
because two sessions never share the per-session column. The full lifetime table is in
[ownership.md](ownership.md#rust-composition).

### Failed startup

There are two failure points, and neither leaves a session to close:

- `build()` returns a `BuildError` (above). Fix the configuration; no session was opened.
- `start` / `resume` returns an `OpenError`:
  - `Configuration(BuildError)`: a build problem that is only checked at open, such as a
    custom engine's capabilities.
  - `Store(...)`: the journal could not be created, read or locked (another process has the
    session open).
  - `Scope(...)`: an extension scope without a matching provider (or the reverse), or local
    skill roots while skills are host-owned.
  - `Unauthorized`: `resume` without a store or without `authorize_resume(id)`.
  - `Incompatible`: the stored scope digest or model provider differs from this open.
  - `Preparation(...)`: the preparation task failed to join.

If `start` fails, nothing is running: there are no events to drain and nothing to close.

### Terminal errors

`TurnFinished` ends a turn and `Closed` ends the session; they are different events.

- `TurnFinished { outcome, .. }` carries a `TurnOutcome`: `Done`, `MaxTurns`, `Refused`,
  `Interrupted` (cancelled), `SandboxLost`, `Failed` (the API failed after retries),
  `ContextFull` (nothing fits and compaction did not help), `BudgetExceeded` (a cap on
  retries, wall time, tokens or cost) or `LoopDetected` (the model repeated itself). The
  session stays usable after most of them; `SandboxLost` does not.
- `EventKind::Error { message }` reports a failed model request (the turn then ends as
  `Failed`), a rejected operation, or a journal write that failed. A journal failure does
  not end the session: it goes on unsaved and says so once.

The example panics on anything but `Done`, which is right for a test and wrong for an
application: match the outcome and decide whether to retry, prompt again or close.

### Cleanup

- `close()` ends the session and destroys the sandbox, without waiting for a running turn.
  It is bounded (about 4 s for a sandbox still starting and 4 s for the destroy); past that
  the error is reported and teardown continues in the background. `Closed` is the last
  event, carrying the destroyed sandbox id or the destroy error.
- Wait for `Closed` before reopening the same session id: the store locks a journal that is
  open. Dropping the last `EngineHandle` also closes, but an explicit close plus drain is
  deterministic.
- With `MemorySessionStore`, nothing survives the process exit. Use a file store
  ([Replace a provider](#replace-a-provider)) when the session must.

## Caller tools

A caller tool belongs to the application. The engine advertises its schema but never runs
it: it announces the call with `ToolCallWaiting { id, name, input }` and waits for the
application's answer. The example's tool is:

```rust
fn issue_lookup_tool() -> Value {
    json!({
        "name": "issue_lookup",
        "description": "Read one issue from the review application's tracker.",
        "input_schema": {
            "type": "object",
            "properties": { "issue": { "type": "integer" } },
            "required": ["issue"]
        }
    })
}
```

It is registered with `.caller_tool(issue_lookup_tool())`. The application validates the
name and input, then answers the exact call id:

```rust
EventKind::ToolCallWaiting { id, name, input } => {
    if name != "issue_lookup" {
        // Answer with an error rather than leaving the engine waiting.
        handle
            .submit_tool_result(
                &id,
                json!({"error": format!("unexpected tool `{name}`")}),
                true,
            )
            .expect("the session is still open");
        continue;
    }
    let issue = input["issue"].as_u64();
    let (output, is_error) = match issue {
        Some(151) => (
            json!({
                "issue": 151,
                "title": "Review policy versioning",
                "state": "open",
                "policy": "Two reviewers approve; security changes need one more.",
            }),
            false,
        ),
        Some(n) => (json!({"error": format!("unknown issue {n}")}), true),
        None => (
            json!({"error": "issue_lookup needs an integer `issue`"}),
            true,
        ),
    };
    handle
        .submit_tool_result(&id, output, is_error)
        .expect("the session is still open");
    lookups += 1;
}
```

Rules that matter:

- Answer the id you were given. An answer no call waits for is answered with an error.
- Always answer, even for an unknown tool or invalid input: a silent caller leaves the turn
  waiting. A call waits `caller_tool_timeout` (300 s by default), is then answered as a
  timeout error the model sees, and the turn goes on. `Cancel` and `Close` end the wait.
- `is_error: true` marks the result as an error for the model; the JSON is otherwise
  passed through as the tool result.
- Caller tool input and output enter the conversation and the journal. Keep credentials
  and confidential identifiers out of them ([ownership.md](ownership.md#extension-query-lifecycle),
  [sessions.md](sessions.md#session-storage)).

## Resume

Closing a stored session does not end its journal. The example checks its own access to the
saved id, then authorizes the resume. The extra check below shows what happens without that
authorization:

```rust
use sandcrab_agent::OpenError;

// The application must authorize this exact id before a resume.
let denied = agent.resume(&id, SessionOptions::new().scope(SCOPE)).await;
assert!(matches!(denied, Err(OpenError::Unauthorized)));

// The host checks its own access to the saved id before authorizing a resume.
// `MemorySessionStore` lives in this process only: this proves the resume path, not
// durability across a process exit.
let saved = store.summarize(&id)?;
assert_eq!(saved.id, id);
assert_eq!(saved.turns, 1);

// Resume: same scope, explicit authorization for this exact id.
let (resumed, mut resumed_events) = agent
    .resume(
        &id,
        SessionOptions::new().scope(SCOPE).authorize_resume(&id),
    )
    .await?;
assert_eq!(
    resumed.history().await?,
    history,
    "the earlier conversation is restored"
);
resumed.prompt("Restate the recommendation for the reviewer.")?;
let lookups = run_turn(&resumed, &mut resumed_events).await;
assert_eq!(lookups, 0, "the resumed turn reuses the earlier lookup");
close_and_wait(&resumed, &mut resumed_events).await;
```

What each part does:

- The first `resume` passes no authorization, so it is refused with `Unauthorized`.
  `authorize_resume(&id)` records the application's decision, and it belongs after the
  application has checked the user's access to that exact id (`summarize` is its listing
  check here).
- `resume` also refuses with `Incompatible` when the stored scope digest or model provider
  does not match. The stored raw scope is never read back: the application supplies fresh
  grants on every resume.
- The journal is replayed into the new session, so `history()` equals the earlier one. The
  resumed turn's scripted reply is text-only, and `lookups == 0` shows the caller loop
  answered no lookup: the earlier one is already in the restored history. On resume the
  model is also told that the sandbox is new.

What survives is a store question, not an API question. `MemorySessionStore` proves the
path in one process; a `FileSessionStore` survives a restart. The survival table, the
journal record types and the sensitivity warning are in
[sessions.md](sessions.md#session-storage) and [sessions.md](sessions.md#what-survives).

Cancellation is covered by an executable offline test instead of the example:

```sh
cargo test -p sandcrab-agent --test engine cancel
```

It exercises `EngineHandle::cancel` (for example
`cancel_or_close_ends_the_wait_for_a_caller_answer_at_once`).

## Replace a provider

The builder's replaceable pieces are the two boundaries, `LlmClient` (model) and
`ToolExecutor` (execution), and six ports: `context`, `store`, `skills`, `engine`, `memory`
and `knowledge`. Each is one builder call; `build()` rejects a duplicate registration or a
conflicting combination. The complete matrix (method, default, lifetime, conflict and
source for each) is in [ownership.md](ownership.md#boundaries-and-ports).

### A file store

The smallest change is the store construction; everything else in the example stays:

```rust
use sandcrab_agent::ports::store::{FileSessionStore, SessionStore};

let store = Arc::new(FileSessionStore::new("sessions".into()));
```

`.file_store("sessions")` is the same call when the application does not need to read the
store back. The journal is written under the root, one `<id>.jsonl` per session, with the
events and a listing sidecar beside it; a journal open in another process is locked against
a second writer. The resume path is unchanged, but now it works across process restarts.
Give a multi-user service a dedicated store root and its own scope per user
([sessions.md](sessions.md#session-storage)).

### A custom context factory

`context_factory` is the only context setter: there is no shared context object, and the
factory runs once for every start and resume. This change keeps the native policy but takes
over its construction:

```rust
use sandcrab_agent::{engine::ContextConfig, ports::context::NativeContextProvider};

// Add to the builder chain of the example, before `.build()?`:
.context_factory(|| {
    Box::new(NativeContextProvider::new(
        ContextConfig::default(),
        "You review changes.",
        &[],
    ))
})
```

The factory must return fresh state, because each session gets its own provider. To change
the policy instead of its configuration, implement `ContextProvider`
([`ports/context.rs`](../crates/sandcrab-agent/src/ports/context.rs)): `prepare` decides
what reaches one request, `plan_compaction` / `finish_compaction` propose a reduction, and
the session validates, journals and commits it. A provider never emits events or calls
tools.

### A memory provider

[`crates/sandcrab-agent/examples/memory_provider.rs`](../crates/sandcrab-agent/examples/memory_provider.rs)
is a complete offline example of a plugin:

```sh
cargo run -p sandcrab-agent --example memory_provider
```

It prints `The model received the user's test runner preference.` Its `Preferences`
service implements `MemoryProvider::recall`, refusing a scope it does not serve; the
builder binds it with `.memory_provider(Arc::new(Preferences))`, and the session grants it
with `SessionOptions::memory_scope(...)`. The scripted model calls `memory_recall`, and the
bounded evidence reaches the next model request once. Neither registration grants write
access, and Sandcrab ships no long-term store: the provider owns persistence. What persists
in the journal (the query, a receipt, model quotations), the query lifecycle and the
ownership rules are in [ownership.md](ownership.md#extension-query-lifecycle); what is
recalled across sessions is in [sessions.md](sessions.md#what-survives) (nothing
automatically).

## Optional: run the tools in a sandbox

This is the other execution choice and is separate from the offline example above.
`sandbox(spawner)` installs the Sandcrab tool catalog and a lazy executor: no sandbox
starts when the session opens, the first round with a call that needs one starts it
(`SandboxReady`), and a failed start ends that turn with `SandboxLost`. The application
supplies an `Arc<dyn SandboxSpawner>` whose `spawn` returns a `Sandbox` with an explicitly
selected backend and workspace policy (`sandcrab_agent::engine::SandboxSpawner`).
`serve/runtime.rs`'s `Spawner` and the builder tests are in-repo implementations to read.

Prerequisites, all of them real:

- A backend that can start on this host and its host setup: Docker (Linux, or macOS over
  the `tcp` transport), libkrun on Apple Silicon macOS after `sandcrab libkrun install`,
  Firecracker on Linux KVM. See [hosting.md](hosting.md) and [execution.md](execution.md).
- A `crabd` guest binary for the guest architecture and a template image built from it
  (`templates/build.sh`), or image mode on a cloud backend. See [crab.md](crab.md).
- The SDK feature for the chosen backend (the crate's default features include `docker`,
  `firecracker` and `libkrun`).

The builder call is `.sandbox(spawner)` in place of `.without_tools()`. The real-backend
commands in this repository are the ignored end-to-end tests, which need a daemon or a
microVM host:

```sh
cargo test -p sandcrab-agent --test docker_e2e -- --ignored    # needs Docker
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored   # needs libkrun
```

**Not run for this guide**: the sandbox path needs a backend, a template image and host
setup, and the offline example deliberately starts none. The commands above are the
repository's real-backend test paths, not something this page executed. Lazy start,
sandbox loss, idle stop and close semantics are in [sessions.md](sessions.md#lazy-execution)
and [execution.md](execution.md).
