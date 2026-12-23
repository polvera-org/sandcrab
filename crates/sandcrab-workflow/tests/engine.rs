//! The engine from the outside: a workflow, a step type that records what it is asked to do,
//! and a store. No test waits for time to pass: each waits for a change the engine reports.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sandcrab_workflow::{
    Engine, InMemoryStore, RunFilter, RunId, RunRecord, RunState, SqliteStore, StepContext,
    StepDef, StepError, StepId, StepOutcome, StepState, StepType, Workflow, WorkflowError,
    WorkflowStore,
};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc};

/// The test step type. `with` says what it does:
/// `fail: n` fails the first n attempts, `block: true` waits for the gate, `panic: true` panics.
/// Otherwise it is done with `"<id>(<input>; <outputs of its dependencies>)"`.
struct Probe {
    /// The key of every `run`, in order.
    ran: Mutex<Vec<String>>,
    /// The key of every `cancel`.
    cancelled: Mutex<Vec<String>>,
    gate: Semaphore,
}

#[async_trait]
impl StepType for Probe {
    fn check(&self, step: &StepDef) -> Result<(), String> {
        match step.with.get("bad") {
            Some(_) => Err("`bad` is not a setting".into()),
            None => Ok(()),
        }
    }

    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> {
        self.ran.lock().unwrap().push(ctx.key());
        if ctx.step.with["panic"] == true {
            panic!("the probe was told to panic");
        }
        if u64::from(ctx.attempt) <= ctx.step.with["fail"].as_u64().unwrap_or(0) {
            return Err(StepError::new(format!("attempt {} failed", ctx.attempt)));
        }
        if ctx.step.with["block"] == true {
            self.gate.acquire().await.unwrap().forget();
        }
        let outputs: Vec<&str> = ctx.outputs.values().map(String::as_str).collect();
        let input = ctx.input.as_str().unwrap_or_default();
        Ok(StepOutcome::Done(format!(
            "{}({input}; {})",
            ctx.step.id,
            outputs.join(", ")
        )))
    }

    async fn cancel(&self, ctx: StepContext) {
        self.cancelled.lock().unwrap().push(ctx.key());
    }
}

/// An engine with the probe, and every change it reports.
struct Host {
    engine: Engine,
    probe: Arc<Probe>,
    changes: mpsc::UnboundedReceiver<RunRecord>,
}

impl Host {
    fn new(store: Arc<dyn WorkflowStore>) -> Self {
        let probe = Arc::new(Probe {
            ran: Mutex::default(),
            cancelled: Mutex::default(),
            gate: Semaphore::new(0),
        });
        let (sender, changes) = mpsc::unbounded_channel();
        let engine = Engine::new(store)
            .step_type("probe", probe.clone())
            .on_change(Arc::new(move |run| {
                let _ = sender.send(run.clone());
            }));
        Self {
            engine,
            probe,
            changes,
        }
    }

    async fn start(&self, yaml: &str) -> RunId {
        let workflow = Workflow::from_yaml(yaml).unwrap();
        self.engine
            .start(workflow, json!("in"), None)
            .await
            .unwrap()
    }

    /// The first reported change of the run that `is` holds for.
    async fn until(&mut self, is: impl Fn(&RunRecord) -> bool) -> RunRecord {
        loop {
            let run = self.changes.recv().await.expect("the engine is gone");
            if is(&run) {
                return run;
            }
        }
    }

    async fn ended(&mut self) -> RunRecord {
        self.until(|run| run.state != RunState::Running).await
    }

    fn ran(&self) -> Vec<String> {
        self.probe.ran.lock().unwrap().clone()
    }

    fn cancelled(&self) -> Vec<String> {
        self.probe.cancelled.lock().unwrap().clone()
    }
}

fn memory() -> Host {
    Host::new(Arc::new(InMemoryStore::new()))
}

fn states(run: &RunRecord) -> Vec<StepState> {
    run.steps.iter().map(|step| step.state).collect()
}

fn id(step: &str) -> StepId {
    StepId::new(step)
}

fn running(step: &'static str) -> impl Fn(&RunRecord) -> bool {
    move |run| run.step(&id(step)).unwrap().state == StepState::Running
}

const CHAIN: &str = "
steps:
  - { id: c, type: probe, depends_on: [b] }
  - { id: a, type: probe }
  - { id: b, type: probe, depends_on: [a] }
";

#[tokio::test]
async fn a_chain_runs_to_the_end_in_order_with_outputs_passed_on() {
    let mut host = memory();
    let run = host.start(CHAIN).await;
    let end = host.ended().await;

    assert_eq!(end.state, RunState::Done);
    assert_eq!(states(&end), [StepState::Done; 3]);
    assert_eq!(
        host.ran(),
        [
            format!("{run}:a:1"),
            format!("{run}:b:1"),
            format!("{run}:c:1")
        ]
    );
    assert_eq!(
        end.step(&id("c")).unwrap().output.as_deref(),
        Some("c(in; b(in; a(in; )))")
    );
    assert!(end.finished_at.is_some());
    assert_eq!(host.engine.run(&run).unwrap(), Some(end));
}

#[tokio::test]
async fn a_false_condition_skips_its_branch_and_the_run_is_done() {
    let mut host = memory();
    host.start(
        "
steps:
  - { id: fix, type: probe, depends_on: [changes-wanted, review] }
  - { id: after-fix, type: probe, depends_on: [fix] }
  - { id: review, type: probe }
  - id: changes-wanted
    type: condition
    depends_on: [review]
    with: { step: review, contains: 'VERDICT: CHANGES' }
  - id: approved
    type: condition
    depends_on: [review]
    with: { step: review, contains: 'VERDICT: CHANGES', not: true }
  - { id: merge, type: probe, depends_on: [approved] }
",
    )
    .await;
    let end = host.ended().await;

    assert_eq!(end.state, RunState::Done);
    let state = |step| end.step(&id(step)).unwrap().state;
    assert_eq!(state("changes-wanted"), StepState::Skipped);
    assert_eq!(state("fix"), StepState::Skipped);
    assert_eq!(state("after-fix"), StepState::Skipped);
    assert_eq!(state("approved"), StepState::Done);
    assert_eq!(state("merge"), StepState::Done);
    assert_eq!(host.ran().len(), 2, "review and merge: {:?}", host.ran());
    let reason = end.step(&id("fix")).unwrap().output.clone().unwrap();
    assert_eq!(reason, "changes-wanted was skipped");
}

#[tokio::test]
async fn a_failing_step_is_retried_then_fails_and_what_follows_stays_waiting() {
    let mut host = memory();
    let run = host
        .start(
            "
steps:
  - { id: a, type: probe, with: { fail: 99 }, retry: 2 }
  - { id: b, type: probe, depends_on: [a] }
",
        )
        .await;
    let end = host.ended().await;

    assert_eq!(end.state, RunState::Failed);
    assert_eq!(states(&end), [StepState::Failed, StepState::Waiting]);
    assert_eq!(
        host.ran(),
        [
            format!("{run}:a:1"),
            format!("{run}:a:2"),
            format!("{run}:a:3")
        ]
    );
    let a = end.step(&id("a")).unwrap();
    assert_eq!(
        (a.attempt, a.error.as_deref()),
        (3, Some("attempt 3 failed"))
    );
}

#[tokio::test]
async fn a_step_that_fails_once_is_done_on_its_retry() {
    let mut host = memory();
    host.start("steps: [{ id: a, type: probe, with: { fail: 1 }, retry: 1 }]")
        .await;
    let end = host.ended().await;

    assert_eq!(end.state, RunState::Done);
    let a = &end.steps[0];
    assert_eq!(
        (a.state, a.attempt, a.error.as_deref()),
        (StepState::Done, 2, None)
    );
}

#[tokio::test]
async fn retry_by_hand_reopens_a_finished_run() {
    let mut host = memory();
    let run = host
        .start(
            "
steps:
  - { id: a, type: probe, with: { fail: 1 } }
  - { id: b, type: probe, depends_on: [a] }
",
        )
        .await;
    let failed = host.ended().await;
    assert_eq!(failed.state, RunState::Failed);
    host.engine.acknowledge(&run).unwrap();

    let not_failed = host.engine.retry(&run, &id("b")).await;
    assert!(
        matches!(not_failed, Err(WorkflowError::NotRetryable(_))),
        "{not_failed:?}"
    );

    host.engine.retry(&run, &id("a")).await.unwrap();
    let reopened = host.until(|run| run.state == RunState::Running).await;
    assert_eq!(reopened.finished_at, None);
    assert!(
        !reopened.acknowledged,
        "the second end must reach the host too"
    );

    let end = host.ended().await;
    assert_eq!(end.state, RunState::Done);
    assert_eq!(states(&end), [StepState::Done; 2]);
    assert_eq!(
        host.ran(),
        [
            format!("{run}:a:1"),
            format!("{run}:a:2"),
            format!("{run}:b:1")
        ]
    );
}

const TWO_BLOCKED: &str = "
steps:
  - { id: a, type: probe, with: { block: true } }
  - { id: b, type: probe, with: { block: true } }
  - { id: c, type: probe, depends_on: [a] }
";

#[tokio::test]
async fn cancel_of_a_run_stops_its_steps() {
    let mut host = memory();
    let run = host.start(TWO_BLOCKED).await;

    host.engine.cancel(&run).await.unwrap();

    let end = host.engine.run(&run).unwrap().unwrap();
    assert_eq!(end.state, RunState::Cancelled);
    assert_eq!(states(&end), [StepState::Cancelled; 3]);
    assert_eq!(
        host.cancelled(),
        [format!("{run}:a:1"), format!("{run}:b:1")]
    );

    // The run is not reopened by a gate that opens late, or by a second cancel.
    host.probe.gate.add_permits(2);
    host.engine.cancel(&run).await.unwrap();
    assert_eq!(host.cancelled().len(), 2);
    assert_eq!(host.engine.run(&run).unwrap().unwrap(), end);

    // Each cancelled step is retried by hand; the run is done when the last one is.
    for step in ["a", "b", "c"] {
        host.engine.retry(&run, &id(step)).await.unwrap();
    }
    let end = host.until(|run| run.state == RunState::Done).await;
    assert_eq!(states(&end), [StepState::Done; 3]);
}

#[tokio::test]
async fn cancel_of_one_step_stops_that_step_only() {
    let mut host = memory();
    let run = host.start(TWO_BLOCKED).await;

    host.engine.cancel_step(&run, &id("a")).await.unwrap();
    assert_eq!(host.cancelled(), [format!("{run}:a:1")]);
    let now = host.engine.run(&run).unwrap().unwrap();
    assert_eq!(now.state, RunState::Running);
    assert_eq!(
        states(&now),
        [StepState::Cancelled, StepState::Running, StepState::Waiting]
    );

    host.probe.gate.add_permits(1);
    let end = host.ended().await;
    assert_eq!(
        end.state,
        RunState::Failed,
        "a run with a cancelled step did not do its work"
    );
    assert_eq!(
        states(&end),
        [StepState::Cancelled, StepState::Done, StepState::Waiting]
    );

    let unknown = host.engine.cancel_step(&run, &id("z")).await;
    assert!(
        matches!(unknown, Err(WorkflowError::StepNotFound(_))),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn a_step_type_that_panics_fails_its_step() {
    let mut host = memory();
    host.start("steps: [{ id: a, type: probe, with: { panic: true } }]")
        .await;
    let end = host.ended().await;

    assert_eq!(end.state, RunState::Failed);
    assert_eq!(
        end.steps[0].error.as_deref(),
        Some("the step type panicked")
    );
}

/// Starts a run on one runtime and drops the runtime with a step running: every task of the
/// engine is gone, as after a restart of the host. Then a new engine on `reopen()` recovers.
fn recover_runs_the_step_again(
    store: Arc<dyn WorkflowStore>,
    reopen: impl FnOnce() -> Arc<dyn WorkflowStore>,
) {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    };
    let workflow = "
steps:
  - { id: a, type: probe }
  - { id: b, type: probe, depends_on: [a], with: { block: true } }
  - { id: c, type: probe, depends_on: [b] }
";

    let before = runtime();
    let run = before.block_on(async {
        let mut host = Host::new(store);
        let run = host.start(workflow).await;
        host.until(running("b")).await;
        // Until `b` has been called: it then waits at its gate.
        while host.ran().len() < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(host.ran(), [format!("{run}:a:1"), format!("{run}:b:1")]);
        run
    });
    drop(before);

    runtime().block_on(async {
        let mut host = Host::new(reopen());
        let stored = host.engine.run(&run).unwrap().unwrap();
        assert_eq!(stored.state, RunState::Running);
        assert_eq!(
            states(&stored),
            [StepState::Done, StepState::Running, StepState::Waiting]
        );

        host.probe.gate.add_permits(1);
        host.engine.recover().await.unwrap();
        // A second call starts nothing twice.
        host.engine.recover().await.unwrap();
        let end = host.ended().await;

        assert_eq!(end.state, RunState::Done);
        assert_eq!(
            host.ran(),
            [format!("{run}:b:1"), format!("{run}:c:1")],
            "b again with the same key and attempt, a not again"
        );
        assert_eq!(end.step(&id("b")).unwrap().attempt, 1);
        assert_eq!(
            end.step(&id("c")).unwrap().output.as_deref(),
            Some("c(in; b(in; a(in; )))")
        );
    });
}

#[test]
fn recover_after_a_restart_in_memory() {
    let store: Arc<dyn WorkflowStore> = Arc::new(InMemoryStore::new());
    let same = store.clone();
    recover_runs_the_step_again(store, || same);
}

#[test]
fn recover_after_a_restart_from_a_sqlite_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.sqlite3");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    // The first store is dropped with its runtime; the second opens the same file.
    recover_runs_the_step_again(store, || Arc::new(SqliteStore::open(&path).unwrap()));
}

#[tokio::test]
async fn a_bad_workflow_is_refused_at_start_with_nothing_saved() {
    let host = memory();
    let start = |workflow: Workflow| host.engine.start(workflow, json!(null), None);

    let unknown_type =
        Workflow::from_yaml("steps: [{ id: a, type: probe }, { id: b, type: email }]");
    let refused = start(unknown_type.unwrap()).await;
    assert!(
        matches!(&refused, Err(WorkflowError::UnknownStepType { step, kind }) if *step == id("b") && kind == "email"),
        "{refused:?}"
    );

    let bad_with = Workflow::from_yaml(
        "steps: [{ id: a, type: probe }, { id: b, type: probe, with: { bad: 1 } }]",
    );
    let refused = start(bad_with.unwrap()).await;
    assert!(
        matches!(&refused, Err(WorkflowError::BadStep { step, .. }) if *step == id("b")),
        "{refused:?}"
    );

    let bad_condition =
        Workflow::from_yaml("steps: [{ id: a, type: condition, with: { step: a, equals: x } }]");
    let refused = start(bad_condition.unwrap()).await;
    assert!(
        matches!(refused, Err(WorkflowError::BadStep { .. })),
        "{refused:?}"
    );

    // A file with a cycle, an unknown key or a schedule is not a workflow at all.
    for file in [
        "steps: [{ id: a, type: probe, depends_on: [b] }, { id: b, type: probe, depends_on: [a] }]",
        "steps: [{ id: a, type: probe, timeout: 5 }]",
        "on: schedule\nsteps: [{ id: a, type: probe }]",
    ] {
        let refused = Workflow::from_yaml(file);
        assert!(
            matches!(refused, Err(WorkflowError::Invalid(_))),
            "{file}: {refused:?}"
        );
    }
    // A workflow built in code is checked by `start` too.
    let mut cycle = Workflow::from_yaml("steps: [{ id: a, type: probe }]").unwrap();
    cycle.steps[0].depends_on = vec![id("a")];
    let refused = start(cycle).await;
    assert!(
        matches!(refused, Err(WorkflowError::Invalid(_))),
        "{refused:?}"
    );

    assert_eq!(host.engine.runs(&RunFilter::default()).unwrap(), []);
    assert_eq!(host.ran(), [] as [String; 0]);
}

async fn acknowledge_and_the_filters(store: Arc<dyn WorkflowStore>) {
    let mut host = Host::new(store);
    let one = "steps: [{ id: a, type: probe }]";
    let start = |origin: &str| {
        host.engine.start(
            Workflow::from_yaml(one).unwrap(),
            json!({ "n": 1 }),
            Some(origin.into()),
        )
    };
    let first = start("chat-1").await.unwrap();
    let second = start("chat-2").await.unwrap();
    host.ended().await;
    host.ended().await;
    let blocked = host
        .start("steps: [{ id: a, type: probe, with: { block: true } }]")
        .await;

    let list = |filter: RunFilter| -> Vec<String> {
        host.engine
            .runs(&filter)
            .unwrap()
            .into_iter()
            .map(|run| run.id.to_string())
            .collect()
    };
    let all = RunFilter::default;
    assert_eq!(
        list(all()),
        [blocked.as_str(), second.as_str(), first.as_str()],
        "newest first"
    );
    assert_eq!(
        list(RunFilter {
            limit: Some(2),
            ..all()
        }),
        [blocked.as_str(), second.as_str()]
    );
    assert_eq!(
        list(RunFilter {
            origin: Some("chat-1".into()),
            ..all()
        }),
        [first.as_str()]
    );
    assert_eq!(
        list(RunFilter {
            unfinished: true,
            ..all()
        }),
        [blocked.as_str()]
    );
    let unacknowledged = || RunFilter {
        unacknowledged: true,
        ..all()
    };
    assert_eq!(
        list(unacknowledged()),
        [second.as_str(), first.as_str()],
        "ended ones only"
    );

    host.engine.acknowledge(&first).unwrap();
    assert_eq!(list(unacknowledged()), [second.as_str()]);
    assert_eq!(list(all()).len(), 3, "a saved run keeps its place");
    assert_eq!(list(all())[2], first.as_str());
    let stored = host.engine.run(&first).unwrap().unwrap();
    assert!(stored.acknowledged);
    assert_eq!(
        (stored.input.clone(), stored.origin.as_deref()),
        (json!({ "n": 1 }), Some("chat-1"))
    );

    let running = host.engine.acknowledge(&blocked);
    assert!(
        matches!(running, Err(WorkflowError::StillRunning(_))),
        "{running:?}"
    );
    let unknown = host.engine.acknowledge(&RunId::new("no-such-run"));
    assert!(
        matches!(unknown, Err(WorkflowError::RunNotFound(_))),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn acknowledge_and_the_filters_in_memory() {
    acknowledge_and_the_filters(Arc::new(InMemoryStore::new())).await;
}

#[tokio::test]
async fn acknowledge_and_the_filters_in_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("host.sqlite3")).unwrap();
    acknowledge_and_the_filters(Arc::new(store)).await;
}

#[test]
fn a_sqlite_store_gives_back_what_was_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.sqlite3");
    let host_rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let saved = host_rt.block_on(async {
        let mut host = Host::new(Arc::new(SqliteStore::open(&path).unwrap()));
        let mut workflow = Workflow::from_yaml(CHAIN).unwrap();
        workflow.name = "chain".into();
        workflow.description = Some("Three steps.".into());
        host.engine
            .start(workflow, json!({ "change": "x" }), None)
            .await
            .unwrap();
        host.ended().await
    });
    drop(host_rt);

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(store.load(&saved.id).unwrap(), Some(saved.clone()));
    assert_eq!(store.list(&RunFilter::default()).unwrap(), [saved]);
}
