//! The engine from the outside: a workflow, a step type that records what it is asked to do,
//! and a store. No test waits for time to pass: each waits for a change the engine reports, or
//! holds a window open with a gate or a channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
#[cfg(feature = "sqlite")]
use sandcrab_workflow::SqliteStore;
use sandcrab_workflow::{
    Engine, InMemoryStore, RunFilter, RunId, RunRecord, RunState, StepContext, StepDef, StepError,
    StepId, StepOutcome, StepState, StepType, StoreError, Workflow, WorkflowError, WorkflowStore,
};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc};

/// The test step type. `with` says what it does:
/// `fail: n` fails the first n attempts, `block: true` waits for the gate, `panic: true` panics,
/// `slow_cancel: true` makes its cancel wait for the cancel gate.
/// Otherwise it is done with `"<id>(<input>; <outputs of its dependencies>)"`.
struct Probe {
    /// The key of every `run`, in order.
    ran: Mutex<Vec<String>>,
    /// The key of every `cancel` that has returned.
    cancelled: Mutex<Vec<String>>,
    /// One permit for each of them.
    stopped: Semaphore,
    gate: Semaphore,
    cancel_gate: Semaphore,
}

impl Probe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ran: Mutex::default(),
            cancelled: Mutex::default(),
            stopped: Semaphore::new(0),
            gate: Semaphore::new(0),
            cancel_gate: Semaphore::new(0),
        })
    }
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
        if ctx.step.with["slow_cancel"] == true {
            self.cancel_gate.acquire().await.unwrap().forget();
        }
        self.cancelled.lock().unwrap().push(ctx.key());
        self.stopped.add_permits(1);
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
        let probe = Probe::new();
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

    /// Sorted: the steps of a run are stopped side by side.
    fn cancelled(&self) -> Vec<String> {
        let mut cancelled = self.probe.cancelled.lock().unwrap().clone();
        cancelled.sort();
        cancelled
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
async fn cancel_of_a_run_stops_its_running_steps_and_leaves_the_waiting_ones() {
    let mut host = memory();
    let run = host.start(TWO_BLOCKED).await;

    host.engine.cancel(&run).await.unwrap();

    let end = host.engine.run(&run).unwrap().unwrap();
    assert_eq!(end.state, RunState::Cancelled);
    assert_eq!(
        states(&end),
        [
            StepState::Cancelled,
            StepState::Cancelled,
            StepState::Waiting
        ]
    );
    assert_eq!(
        host.cancelled(),
        [format!("{run}:a:1"), format!("{run}:b:1")]
    );

    // The run is not reopened by a gate that opens late. A second cancel changes nothing in
    // it, and stops the cancelled steps again.
    host.probe.gate.add_permits(2);
    host.engine.cancel(&run).await.unwrap();
    assert_eq!(host.cancelled().len(), 4);
    assert_eq!(host.engine.run(&run).unwrap().unwrap(), end);
    let waiting = host.engine.retry(&run, &id("c")).await;
    assert!(
        matches!(waiting, Err(WorkflowError::NotRetryable(_))),
        "{waiting:?}"
    );

    // A retry of the stopped steps takes the run up again, and it goes on to the end.
    host.engine.retry(&run, &id("a")).await.unwrap();
    host.engine.retry(&run, &id("b")).await.unwrap();
    let end = host.until(|run| run.state == RunState::Done).await;
    assert_eq!(states(&end), [StepState::Done; 3]);
    assert_eq!(end.step(&id("c")).unwrap().attempt, 1);
}

#[tokio::test]
async fn a_retry_of_the_one_stopped_step_takes_a_cancelled_run_to_its_end() {
    let mut host = memory();
    let run = host
        .start(
            "
steps:
  - { id: a, type: probe }
  - { id: b, type: probe, depends_on: [a], with: { block: true } }
  - { id: c, type: probe, depends_on: [b] }
",
        )
        .await;
    host.until(running("b")).await;

    host.engine.cancel(&run).await.unwrap();
    let cancelled = host.ended().await;
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert_eq!(
        states(&cancelled),
        [StepState::Done, StepState::Cancelled, StepState::Waiting]
    );

    host.probe.gate.add_permits(1);
    host.engine.retry(&run, &id("b")).await.unwrap();
    let end = host.ended().await;
    assert_eq!(end.state, RunState::Done);
    assert_eq!(states(&end), [StepState::Done; 3]);
    assert_eq!(
        host.ran(),
        [
            format!("{run}:a:1"),
            format!("{run}:b:1"),
            format!("{run}:b:2"),
            format!("{run}:c:1")
        ]
    );

    // A cancel of a step that is done changes nothing, so the end is not reported twice: the
    // next change is of the next run.
    host.engine.cancel_step(&run, &id("a")).await.unwrap();
    let next = host.start("steps: [{ id: a, type: probe }]").await;
    assert_eq!(host.changes.recv().await.unwrap().id, next);
}

/// Like a step that starts an agent's turn: `run` starts its outside work in a part with no
/// `await`, which the test holds open.
struct Turn {
    entered: mpsc::UnboundedSender<()>,
    go_on: Mutex<std::sync::mpsc::Receiver<()>>,
    /// The key of each turn that is running outside.
    live: Mutex<Vec<String>>,
    cancel_found_nothing: AtomicBool,
}

#[async_trait]
impl StepType for Turn {
    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> {
        self.entered.send(()).unwrap();
        self.go_on.lock().unwrap().recv().unwrap();
        self.live.lock().unwrap().push(ctx.key());
        std::future::pending().await
    }

    async fn cancel(&self, ctx: StepContext) {
        let mut live = self.live.lock().unwrap();
        let before = live.len();
        live.retain(|key| *key != ctx.key());
        if live.len() == before {
            self.cancel_found_nothing.store(true, SeqCst);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancel_waits_for_a_run_that_is_starting_its_work() {
    let (entered, mut in_run) = mpsc::unbounded_channel();
    let (go_on, held) = std::sync::mpsc::channel();
    let turn = Arc::new(Turn {
        entered,
        go_on: Mutex::new(held),
        live: Mutex::default(),
        cancel_found_nothing: AtomicBool::new(false),
    });
    let (sender, mut changes) = mpsc::unbounded_channel();
    let engine = Engine::new(Arc::new(InMemoryStore::new()))
        .step_type("turn", turn.clone())
        .on_change(Arc::new(move |run| {
            let _ = sender.send(run.clone());
        }));
    let workflow = Workflow::from_yaml("steps: [{ id: a, type: turn }]").unwrap();
    let run = engine.start(workflow, json!(null), None).await.unwrap();
    in_run.recv().await.unwrap();

    let cancel = tokio::spawn({
        let engine = engine.clone();
        async move { engine.cancel(&run).await }
    });
    // The cancel is saved, and `run` is still in its part with no `await`.
    while changes.recv().await.unwrap().state != RunState::Cancelled {}
    assert!(
        !cancel.is_finished(),
        "the cancel must wait for `run` to end"
    );

    go_on.send(()).unwrap();
    cancel.await.unwrap().unwrap();
    assert!(
        !turn.cancel_found_nothing.load(SeqCst),
        "the step type was told to stop before `run` had started the turn"
    );
    assert_eq!(*turn.live.lock().unwrap(), [] as [String; 0]);
}

#[tokio::test]
async fn cancel_goes_on_when_its_caller_goes_away_and_a_second_cancel_stops_again() {
    let host = memory();
    let run = host
        .start(
            "
steps:
  - { id: a, type: probe, with: { block: true, slow_cancel: true } }
  - { id: b, type: probe, with: { block: true, slow_cancel: true } }
  - { id: c, type: probe, with: { block: true, slow_cancel: true } }
",
        )
        .await;

    // The caller goes away after the first poll, as an HTTP handler whose client disconnects.
    tokio::select! {
        biased;
        _ = host.engine.cancel(&run) => panic!("no step type has cancelled yet"),
        () = std::future::ready(()) => {}
    }
    let stored = host.engine.run(&run).unwrap().unwrap();
    assert_eq!(stored.state, RunState::Cancelled);
    assert_eq!(host.cancelled(), [] as [String; 0]);

    host.probe.cancel_gate.add_permits(3);
    host.probe.stopped.acquire_many(3).await.unwrap().forget();
    let all = [
        format!("{run}:a:1"),
        format!("{run}:b:1"),
        format!("{run}:c:1"),
    ];
    assert_eq!(host.cancelled(), all);

    // A second cancel of the run, which has ended, stops every cancelled step again.
    host.probe.cancel_gate.add_permits(3);
    host.engine.cancel(&run).await.unwrap();
    let twice: Vec<String> = all
        .iter()
        .flat_map(|key| [key.clone(), key.clone()])
        .collect();
    assert_eq!(host.cancelled(), twice);
    assert_eq!(host.engine.run(&run).unwrap().unwrap(), stored);
}

/// A store whose next saves or loads fail, as a database that is busy does.
struct Flaky {
    inner: InMemoryStore,
    fail_saves: AtomicUsize,
    fail_loads: AtomicUsize,
    /// One message for each call that failed.
    failed: mpsc::UnboundedSender<()>,
}

impl Flaky {
    fn fails(&self, left: &AtomicUsize) -> Result<(), StoreError> {
        let mut now = left.load(SeqCst);
        loop {
            if now == 0 {
                return Ok(());
            }
            match left.compare_exchange(now, now - 1, SeqCst, SeqCst) {
                Ok(_) => break,
                Err(seen) => now = seen,
            }
        }
        let _ = self.failed.send(());
        Err(StoreError("database is locked".into()))
    }
}

impl WorkflowStore for Flaky {
    fn save(&self, run: &RunRecord) -> Result<(), StoreError> {
        self.fails(&self.fail_saves)?;
        self.inner.save(run)
    }

    fn load(&self, id: &RunId) -> Result<Option<RunRecord>, StoreError> {
        self.fails(&self.fail_loads)?;
        self.inner.load(id)
    }

    fn list(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, StoreError> {
        self.inner.list(filter)
    }
}

/// How often the engine tries to save the end of a step.
const SAVE_TRIES: usize = 5;

/// Step `a` ends while the store fails `failures` times, in `save` or in `load`.
async fn the_store_fails_when_a_step_ends(failures: usize, in_load: bool) {
    let (failed, mut failure) = mpsc::unbounded_channel();
    let store = Arc::new(Flaky {
        inner: InMemoryStore::new(),
        fail_saves: AtomicUsize::new(0),
        fail_loads: AtomicUsize::new(0),
        failed,
    });
    let mut host = Host::new(store.clone());
    let run = host
        .start(
            "
steps:
  - { id: a, type: probe, with: { block: true } }
  - { id: b, type: probe, depends_on: [a] }
",
        )
        .await;
    let failing = if in_load {
        &store.fail_loads
    } else {
        &store.fail_saves
    };
    failing.store(failures, SeqCst);
    host.probe.gate.add_permits(1);
    for _ in 0..failures {
        failure.recv().await.unwrap();
    }

    let mut ran = vec![format!("{run}:a:1")];
    if failures == SAVE_TRIES {
        // The engine has given up. The result is lost, the step is not: it is Running in
        // the store, and `recover` in the same process runs it again with the same key.
        let stored = store.inner.load(&run).unwrap().unwrap();
        assert_eq!(states(&stored), [StepState::Running, StepState::Waiting]);
        host.probe.gate.add_permits(1);
        host.engine.recover().await.unwrap();
        ran.push(format!("{run}:a:1"));
    }
    let end = host.ended().await;
    assert_eq!(end.state, RunState::Done);
    ran.push(format!("{run}:b:1"));
    assert_eq!(host.ran(), ran);
    assert!(failure.try_recv().is_err(), "no call failed after that");
}

#[tokio::test]
async fn the_end_of_a_step_is_saved_again_after_a_save_that_failed() {
    the_store_fails_when_a_step_ends(1, false).await;
}

#[tokio::test]
async fn the_end_of_a_step_is_saved_again_after_a_load_that_failed() {
    the_store_fails_when_a_step_ends(SAVE_TRIES - 1, true).await;
}

#[tokio::test]
async fn recover_picks_up_a_step_whose_end_could_not_be_saved() {
    the_store_fails_when_a_step_ends(SAVE_TRIES, false).await;
}

#[tokio::test]
async fn recover_picks_up_a_step_whose_run_could_not_be_loaded() {
    the_store_fails_when_a_step_ends(SAVE_TRIES, true).await;
}

#[tokio::test]
async fn the_host_can_call_the_engine_from_on_change() {
    let own: Arc<OnceLock<Engine>> = Arc::default();
    let (sender, mut changes) = mpsc::unbounded_channel();
    let engine = Engine::new(Arc::new(InMemoryStore::new()))
        .step_type("probe", Probe::new())
        .on_change(Arc::new({
            let own = own.clone();
            move |run| {
                if run.state != RunState::Running {
                    own.get().unwrap().acknowledge(&run.id).unwrap();
                }
                let _ = sender.send(run.clone());
            }
        }));
    assert!(own.set(engine.clone()).is_ok());

    for _ in 0..2 {
        let workflow = Workflow::from_yaml(CHAIN).unwrap();
        let run = engine.start(workflow, json!("in"), None).await.unwrap();
        while changes.recv().await.unwrap().state == RunState::Running {}
        let stored = engine.run(&run).unwrap().unwrap();
        assert_eq!((stored.state, stored.acknowledged), (RunState::Done, true));
    }
}

#[tokio::test]
async fn a_panic_in_on_change_does_not_stop_the_run_or_the_later_changes() {
    let calls = AtomicUsize::new(0);
    let (sender, mut changes) = mpsc::unbounded_channel();
    let engine = Engine::new(Arc::new(InMemoryStore::new()))
        .step_type("probe", Probe::new())
        .on_change(Arc::new(move |run| {
            if calls.fetch_add(1, SeqCst) == 1 {
                panic!("the host's callback was told to panic");
            }
            let _ = sender.send(run.clone());
        }));
    let workflow = Workflow::from_yaml(CHAIN).unwrap();
    engine.start(workflow, json!("in"), None).await.unwrap();

    // Four changes: the start and the end of each of three steps. The second is lost.
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(states(&changes.recv().await.unwrap()));
    }
    use StepState::{Done, Running, Waiting};
    assert_eq!(
        seen,
        [
            [Waiting, Running, Waiting],
            [Running, Done, Done],
            [Done, Done, Done]
        ]
    );
}

/// Ends at once, and fails one time in five.
#[derive(Default)]
struct Quick {
    keys: Mutex<Vec<String>>,
}

#[async_trait]
impl StepType for Quick {
    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> {
        self.keys.lock().unwrap().push(ctx.key());
        for _ in 0..random(4) {
            tokio::task::yield_now().await;
        }
        if random(5) == 0 {
            return Err(StepError::new("one time in five"));
        }
        Ok(StepOutcome::Done(ctx.key()))
    }
}

/// A number below `n`.
fn random(n: u64) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
        % n
}

/// Many runs at once, each with cancel, cancel_step and retry at random and then taken to its
/// end by hand: no key runs twice, every change is one the table allows, and no step runs
/// before what it depends on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_hold_under_cancel_and_retry_at_random() {
    let quick = Arc::new(Quick::default());
    let broken: Arc<Mutex<Vec<String>>> = Arc::default();
    let last: Mutex<HashMap<RunId, RunRecord>> = Mutex::default();
    let engine = Engine::new(Arc::new(InMemoryStore::new()))
        .step_type("quick", quick.clone())
        .on_change(Arc::new({
            let broken = broken.clone();
            move |run| {
                let mut broken = broken.lock().unwrap();
                let mut last = last.lock().unwrap();
                if let Some(before) = last.get(&run.id) {
                    for (was, is) in before.steps.iter().zip(&run.steps) {
                        // One change can make two moves: failed, waiting, running.
                        let allowed = was == is
                            || was.state.may_become(is.state)
                            || StepState::ALL.iter().any(|between| {
                                was.state.may_become(*between) && between.may_become(is.state)
                            });
                        if !allowed || is.attempt < was.attempt {
                            broken.push(format!("{was:?} became {is:?}"));
                        }
                    }
                }
                let a_step_runs = run.steps.iter().any(|s| s.state == StepState::Running);
                if a_step_runs != (run.state == RunState::Running) {
                    broken.push(format!("the state of {run:?}"));
                }
                for step in &run.steps {
                    if !matches!(step.state, StepState::Running | StepState::Done) {
                        continue;
                    }
                    for dep in &run.workflow.step(&step.id).unwrap().depends_on {
                        if run.step(dep).unwrap().state != StepState::Done {
                            broken.push(format!("{} before {dep}", step.id));
                        }
                    }
                }
                last.insert(run.id.clone(), run.clone());
            }
        }));
    let workflow = Workflow::from_yaml(
        "
steps:
  - { id: a, type: quick, retry: 1 }
  - { id: b, type: quick, retry: 1 }
  - { id: c, type: quick, depends_on: [a, b], retry: 2 }
  - { id: d, type: quick, depends_on: [a] }
  - { id: e, type: quick, depends_on: [c, d] }
",
    )
    .unwrap();

    let mut runs = Vec::new();
    for _ in 0..120 {
        let engine = engine.clone();
        let workflow = workflow.clone();
        runs.push(tokio::spawn(async move {
            let run = engine.start(workflow, json!(null), None).await.unwrap();
            for _ in 0..12 {
                let step = id(["a", "b", "c", "d", "e"][random(5) as usize]);
                match random(8) {
                    0 => engine.cancel(&run).await.unwrap(),
                    1..=2 => engine.cancel_step(&run, &step).await.unwrap(),
                    3..=5 => {
                        let _ = engine.retry(&run, &step).await;
                    }
                    _ => tokio::task::yield_now().await,
                }
            }
            loop {
                let now = engine.run(&run).unwrap().unwrap();
                match now.state {
                    RunState::Done => break,
                    RunState::Running => tokio::task::yield_now().await,
                    RunState::Failed | RunState::Cancelled => {
                        for step in &now.steps {
                            let _ = engine.retry(&run, &step.id).await;
                        }
                    }
                }
            }
        }));
    }
    for run in runs {
        run.await.unwrap();
    }

    let keys = quick.keys.lock().unwrap().clone();
    let mut distinct = keys.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(keys.len(), distinct.len(), "a key ran twice");
    assert_eq!(*broken.lock().unwrap(), [] as [String; 0]);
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

#[cfg(feature = "sqlite")]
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

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn acknowledge_and_the_filters_in_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("host.sqlite3")).unwrap();
    acknowledge_and_the_filters(Arc::new(store)).await;
}

#[cfg(feature = "sqlite")]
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
