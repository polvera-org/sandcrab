# Workflows

`sandcrab-workflow` runs several steps as one unit of work: a graph of steps with dependencies, a state
for each step, retry, cancel, and recovery after a restart of the host. It is a Rust library. It needs no
sandbox and no agent, and depends on no other Sandcrab crate; a host brings the step types that do its
work and chooses where runs are kept.

This release starts a workflow by hand (`Engine::start`). Schedules, webhooks, loops, templating,
timeouts and a `crab` command are not part of it.

## The file

A workflow is YAML. A host that keeps workflows as files names the workflow after its file
(`workflows/build-review.yaml` is `build-review`).

```yaml
description: Build a change, review it, and fix what the review finds.
steps:
  - id: build
    type: agent_turn
    with:
      agent: inter
      task: Build the change described in the input. Run the checks. Say what you changed.
    retry: 1
  - id: review
    type: agent_turn
    depends_on: [build]
    with:
      agent: vero
      # A block, because the text holds ": ", which ends a plain YAML value.
      task: >-
        Review the change that build describes.
        End with one line, "VERDICT: APPROVE" or "VERDICT: CHANGES".
  - id: changes-wanted
    type: condition
    depends_on: [review]
    with: { step: review, contains: "VERDICT: CHANGES" }
  - id: fix
    type: agent_turn
    depends_on: [changes-wanted, review]
    with:
      agent: inter
      task: Fix what the review found. Run the checks again.
```

Top level:

| Key | Rule |
| :--- | :--- |
| `steps` | Required: 1 to 100 steps |
| `description` | Optional text |
| `name` | Optional. A host that reads a file sets it from the file's name |
| `on` | Optional, and only `manual`. Anything else is refused, so a file that asks for a schedule is never silently left unrun |

A step:

| Key | Rule |
| :--- | :--- |
| `id` | Required, unique: lowercase letters, digits, `-`, `_` |
| `type` | Required: the name of a registered step type |
| `depends_on` | Optional list of ids. The step starts when all of them are done. No cycles |
| `with` | Optional: the step type's own settings |
| `retry` | Optional number, default 0, at most 10: how many times the step is tried again after it fails, with no pause between the tries |

An unknown key is refused, at the top level and in a step, and so is a key given twice. A plain YAML
value ends at `: `, so a text that holds one goes in quotes or in a block (`>-`), as the task of `review`
above; the error for it says so. `Workflow::from_yaml` checks the file;
`Engine::start` checks the graph again, and that every `type` is registered and accepts its step. A
workflow that is refused leaves nothing in the store. The same object can be built in code or read from
JSON (`serde_json::from_value::<Workflow>`); `start` checks it the same way.

There is no templating. A step reads the run's input and the outputs of the steps it depends on; an
output is text.

## States

A step is `waiting`, `running`, `done`, `failed`, `skipped` or `cancelled`. It changes only like this:

| From | To | When |
| :--- | :--- | :--- |
| waiting | running | every dependency is done; `attempt` goes up by one |
| waiting | skipped | a dependency was skipped |
| running | done | the step type returns `Done(output)` |
| running | skipped | the step type returns `Skip(reason)` |
| running | running | the step type returns an error and `attempt <= retry`; `attempt` goes up by one |
| running | failed | the step type returns an error and no try is left |
| running | cancelled | `Engine::cancel` of the run, or `Engine::cancel_step` |
| waiting | cancelled | `Engine::cancel_step` |
| failed, cancelled | waiting | `Engine::retry`, the retry by hand |

A run is `running` while a step is running. When none is, it is `done` if every step is done or
skipped, and `failed` if not. `cancelled` comes only from `Engine::cancel`.

- The steps behind a failed step stay waiting. A retry by hand of the failed step reopens the run, and
  they start when it is done.
- A retry by hand does not reset `attempt`, so a step that used up its `retry` is tried once.
- `cancel` of a run stops its running steps and leaves its waiting steps waiting, as behind a failed
  step. A retry by hand of each stopped step takes the run up again, and it goes on to the end.
- `cancel_step` leaves the rest of the run going. The run then ends `failed`: a step that others wait
  for did not do its work.

## Cancel

`cancel` and `cancel_step` save the new state first, then stop the work, and return when
`StepType::cancel` has returned for every step they stopped.

- The step type is told to stop only when the step's `run` has returned or was dropped. That covers what
  `run` does itself. Work that `run` handed to `spawn_blocking` or to a task it spawned can still start
  after `cancel`: a step type that hands work on must stop that work too.
- A dropped `run` stops at an `await`: a `run` that never reaches one holds the cancel back, and the
  engine sets no limit on that wait. A host that cancels from a request gives the request its own limit.
- `retry` does not wait for a cancel that is still stopping the step: retry after `cancel` has returned.
- The stopping goes on to its end when the caller goes away, for example an HTTP handler whose client
  disconnects.
- A second `cancel` or `cancel_step`, of a run that has ended too, changes nothing in the run and calls
  `StepType::cancel` again for every cancelled step that was started. A host that died between the save
  and the stop leaves the outside work running with the step `cancelled`: cancel again after the
  restart to stop it.

## The `condition` step

The one step type the engine ships. It tests the output of a step it depends on:

```yaml
- id: approved
  type: condition
  depends_on: [review]
  with: { step: review, contains: "VERDICT: APPROVE" }
```

`with` takes `step`, then `contains: <text>` or `equals: <text>` (one of them), and optionally
`not: true`. True is done; false skips the step, and with it every step that depends on it, directly or
not. A run whose steps are all done or skipped is `done`. An if/else is two conditions, one with `not`.

A condition on text a model wrote is as reliable as the model is at writing that text. Ask for one exact
line, as the review step above does.

## A step type of your own

```rust
#[async_trait]
impl StepType for AgentTurn {
    fn check(&self, step: &StepDef) -> Result<(), String> { /* is `with` complete? */ }
    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> { /* do it, wait for the end */ }
    async fn cancel(&self, ctx: StepContext) { /* stop what `run` started */ }
}

let engine = Engine::new(store).step_type("agent_turn", Arc::new(AgentTurn { .. }));
```

`run` returns when the step has ended, however long that takes: a step that waits for an agent, an
approval or a reply just waits. `ctx` holds the step, the run's `input` and `origin`, and `outputs`, the
output of each step in `depends_on`.

**The rule: `run` must be safe to call twice with the same key.** `ctx.key()` is
`{run_id}:{step_id}:{attempt}`. After a restart of the host, `Engine::recover` calls `run` again for
every step that was running, with the same attempt and so the same key. A step type that starts
something outside (a turn, a job, a request) sends the key with it as the idempotency key, and when it is
called again it finds what it started and waits for that. A step type that ignores the key does its work
twice after a restart. If the earlier work was lost with the host, return an error: the ordinary `retry`
rule then applies, with a new attempt and a new key.

`cancel` gets the same context, and is called only when the `run` future with that key has returned or
was dropped (see [Cancel](#cancel)). **It must be safe to call when there is nothing to stop**: `run` may
not have started anything, the work may have ended, and a second cancel calls it again.

A step type that panics fails its step.

## The engine

```rust
let store = Arc::new(SqliteStore::open("host.sqlite3")?);
let engine = Engine::new(store)
    .step_type("agent_turn", Arc::new(AgentTurn { .. }))
    .on_change(Arc::new(|run| { /* update the screen; react to the end */ }));
engine.recover().await?;                       // once, when the host starts

let id = engine.start(workflow, input, Some("chat-42".into())).await?;
engine.cancel(&id).await?;                     // or cancel_step, retry
```

- `start` returns as soon as the run is saved. `origin` is the host's own note of who started it: one
  opaque text, which `RunFilter` matches whole. A host that lists by chat stores the chat id alone in it.
- `on_change` is called after every saved change of a run's state or steps, in order and one call at a
  time, from a queue: on a task of the engine's, outside its lock. The host may call the engine from it
  (`acknowledge` at the end of a run, for example), but must not block on it: the callback is not
  async, so spawn a task for `cancel` or `retry`. A change can be reported just after the call that
  made it has returned, and the store may then already hold a newer one. A panic in it is logged and the
  next change is reported as usual.
- `run` and `runs` read, without the engine's lock. `RunFilter` narrows by `origin`, to `unfinished`
  runs, or to `unacknowledged` ones (ended, and not yet acknowledged), newest first.
- `recover` starts only a step that has no task, so it can be called again later (see
  [When the store fails](#when-the-store-fails)).
- `acknowledge` says that the host has reacted to the end of a run. A host that must react once, even
  across a restart, lists the unacknowledged runs when it starts and acknowledges each after it has
  reacted. A retry that reopens a run clears the mark.
- Use one engine for a store. Two would each run the steps.

## Where runs are kept

`WorkflowStore` has three methods: `save` (the run and all its steps in one transaction), `load` and
`list`. Two stores come with the crate:

- `SqliteStore::open(path)` (feature `sqlite`, on by default) opens its own two connections to the file, one to write and one to read, and
  creates its two tables, `workflow_runs` and `workflow_steps`, if they are missing. The tables belong to
  the store: a host can pass the path of its own database and does not name them in its migrations. It
  uses `rusqlite` 0.37 with bundled SQLite; a host that links `rusqlite` too must use the same version,
  because one build holds one SQLite.
  It has two connections, one that writes and one that reads, so `path` must be a file.
- `InMemoryStore`, for tests and for a host that does not need a run after a restart.

A run keeps the workflow as it was at the start. A later edit of the file changes nothing in it.

A stored run that cannot be read, such as one written by a later version with a key this one does not
know, is logged and left out of `runs` and `recover`; the other runs are not held up. `run` with its id
returns the error.

### When the store fails

- `start`, `cancel`, `cancel_step`, `retry` and `acknowledge` return the store's error, and nothing has
  changed.
- The end of a step has no caller to return to. The engine keeps the result and tries to save it 5
  times. If none works, the result is lost and the step is not: it is still `running` in the store, and
  the next `recover`, in the same process or after a restart, runs it again with the same key.
- `SqliteStore` waits up to 5 seconds for a file that another connection has locked for writing, and
  then fails with "database is locked". While it waits, the engine's other changes wait behind it;
  `run` and `runs` do not. Keep the host's own write transactions on that file short, or give the
  store a file of its own.

## A worked example

[`crates/sandcrab-workflow/examples/build_review.rs`](../crates/sandcrab-workflow/examples/build_review.rs)
runs the file above with a fake agent step:

```sh
cargo run -p sandcrab-workflow --example build_review              # the review asks for changes: fix runs
cargo run -p sandcrab-workflow --example build_review -- approve   # changes-wanted and fix are skipped
```
