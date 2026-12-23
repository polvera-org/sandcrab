//! Runs workflows: applies the state table, saves every change, and keeps one task per
//! running step.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::record::{RunFilter, RunId, RunRecord, RunState, StepRecord, StepState, now};
use crate::step::{Condition, StepContext, StepError, StepOutcome, StepType};
use crate::store::WorkflowStore;
use crate::workflow::{StepId, Workflow, WorkflowError};

/// How often the end of a step is saved before it is left to [`Engine::recover`].
const SAVE_TRIES: u32 = 5;
/// The wait between two tries. A locked SQLite file has already waited in the store.
const SAVE_PAUSE: Duration = Duration::from_millis(100);

/// One try of a step: the attempt is part of the key, as in [`StepContext::key`].
type TaskKey = (RunId, StepId, u32);

/// The task that calls a step's `run`.
struct Task {
    abort: AbortHandle,
    /// Closed when `run` has returned or was dropped, and its result is dealt with.
    ended: watch::Receiver<()>,
}

/// What the engine's one lock guards: every change of a run is read, applied and saved while
/// it is held.
#[derive(Default)]
struct State {
    /// A step's task is here from its start until `run` has really ended.
    tasks: HashMap<TaskKey, Task>,
    /// The queue to the task that calls `on_change`. It starts with the first change.
    changes: Option<mpsc::UnboundedSender<RunRecord>>,
}

/// What a host gives [`Engine::on_change`].
pub type OnChange = Arc<dyn Fn(&RunRecord) + Send + Sync>;

/// Use one engine for a store: two would each run the steps.
#[derive(Clone)]
pub struct Engine {
    store: Arc<dyn WorkflowStore>,
    types: HashMap<String, Arc<dyn StepType>>,
    on_change: Option<OnChange>,
    state: Arc<Mutex<State>>,
}

impl Engine {
    /// An engine that knows the `condition` step.
    pub fn new(store: Arc<dyn WorkflowStore>) -> Self {
        let engine = Self {
            store,
            types: HashMap::new(),
            on_change: None,
            state: Arc::default(),
        };
        engine.step_type("condition", Arc::new(Condition))
    }

    /// Registers a step type under the name that a workflow's `type` uses.
    pub fn step_type(mut self, name: &str, step: Arc<dyn StepType>) -> Self {
        self.types.insert(name.to_string(), step);
        self
    }

    /// Called after every saved change of a run's state or steps (so not after
    /// [`Engine::acknowledge`]), in order, one call at a time. The host updates its screen and
    /// reacts to the end.
    ///
    /// The calls come from a queue, on a task of the engine's and outside its lock, so the
    /// host may call the engine from it. A change can therefore be reported just after the
    /// call that made it has returned, and the store may already hold a newer one. A panic in
    /// it is logged, and the next change is reported as usual.
    pub fn on_change(mut self, f: OnChange) -> Self {
        self.on_change = Some(f);
        self
    }

    /// Manual start. Checks the graph and every step's type and settings, saves the run, and
    /// starts what can start. A workflow that is refused leaves nothing behind.
    pub async fn start(
        &self,
        workflow: Workflow,
        input: serde_json::Value,
        origin: Option<String>,
    ) -> Result<RunId, WorkflowError> {
        workflow.check()?;
        for step in &workflow.steps {
            let unknown = || WorkflowError::UnknownStepType {
                step: step.id.clone(),
                kind: step.kind.clone(),
            };
            let step_type = self.types.get(&step.kind).ok_or_else(unknown)?;
            step_type
                .check(step)
                .map_err(|message| WorkflowError::BadStep {
                    step: step.id.clone(),
                    message,
                })?;
        }
        let steps = workflow
            .steps
            .iter()
            .map(|step| StepRecord {
                id: step.id.clone(),
                state: StepState::Waiting,
                attempt: 0,
                output: None,
                error: None,
                started_at: None,
                finished_at: None,
            })
            .collect();
        let mut run = RunRecord {
            id: RunId::random(),
            workflow,
            input,
            origin,
            state: RunState::Running,
            steps,
            created_at: now(),
            finished_at: None,
            acknowledged: false,
        };
        self.advance(&mut self.lock(), &mut run)?;
        Ok(run.id)
    }

    /// Stops every running step of the run, which is then `Cancelled`. Its waiting steps stay
    /// waiting: a retry by hand of a stopped step takes the run up again.
    ///
    /// Returns when [`StepType::cancel`] has returned for each stopped step. The stopping goes
    /// on to its end if the caller drops this future. Called again, for a run that has ended
    /// too, it calls `StepType::cancel` again for every cancelled step, so a stop that did not
    /// reach the outside work (the host died first) can be repeated.
    pub async fn cancel(&self, run: &RunId) -> Result<(), WorkflowError> {
        self.cancel_steps(run, None).await
    }

    /// Cancels one step, if it is running or waiting. The steps that depend on it stay
    /// waiting, and the rest of the run goes on. Like [`Engine::cancel`], it waits for the
    /// step to stop, and stops a cancelled step again.
    pub async fn cancel_step(&self, run: &RunId, step: &StepId) -> Result<(), WorkflowError> {
        self.cancel_steps(run, Some(step)).await
    }

    /// Retry by hand of a step that failed or was cancelled. A run that had ended is running
    /// again, and is no longer acknowledged.
    pub async fn retry(&self, run: &RunId, step: &StepId) -> Result<(), WorkflowError> {
        let mut state = self.lock();
        let mut run = self.loaded(run)?;
        let record = run
            .step_mut(step)
            .ok_or_else(|| WorkflowError::StepNotFound(step.clone()))?;
        if !matches!(record.state, StepState::Failed | StepState::Cancelled) {
            return Err(WorkflowError::NotRetryable(step.clone()));
        }
        become_state(record, StepState::Waiting);
        self.advance(&mut state, &mut run)
    }

    /// Call when the host starts: runs every step again that was running when the host
    /// stopped, with the same attempt and so the same key, then goes on.
    ///
    /// It starts only a step that has no task, so it can be called again later. It then picks
    /// up a step whose end the engine could not save.
    pub async fn recover(&self) -> Result<(), WorkflowError> {
        let mut state = self.lock();
        let unfinished = RunFilter {
            unfinished: true,
            ..RunFilter::default()
        };
        for run in self.store.list(&unfinished)? {
            self.run_steps(&mut state, &run);
        }
        Ok(())
    }

    /// Reads from the store, without the engine's lock.
    pub fn run(&self, id: &RunId) -> Result<Option<RunRecord>, WorkflowError> {
        Ok(self.store.load(id)?)
    }

    /// Reads from the store, without the engine's lock.
    pub fn runs(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, WorkflowError> {
        Ok(self.store.list(filter)?)
    }

    /// The host has reacted to the end of the run: it leaves the `unacknowledged` list.
    pub fn acknowledge(&self, id: &RunId) -> Result<(), WorkflowError> {
        let _state = self.lock();
        let mut run = self.loaded(id)?;
        if run.state == RunState::Running {
            return Err(WorkflowError::StillRunning(id.clone()));
        }
        run.acknowledged = true;
        Ok(self.store.save(&run)?)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn loaded(&self, id: &RunId) -> Result<RunRecord, WorkflowError> {
        self.store
            .load(id)?
            .ok_or_else(|| WorkflowError::RunNotFound(id.clone()))
    }

    /// The one way a run changes: applies the state table to a run that the caller has
    /// changed, saves it, queues it for the host, and gives every running step its task.
    fn advance(&self, state: &mut State, run: &mut RunRecord) -> Result<(), WorkflowError> {
        settle(run);
        self.store.save(run)?;
        self.report(state, run);
        self.run_steps(state, run);
        Ok(())
    }

    /// Queues a saved change for `on_change`. Queued under the lock, so in the order of the
    /// saves; called by one task, outside the lock.
    fn report(&self, state: &mut State, run: &RunRecord) {
        let Some(on_change) = &self.on_change else {
            return;
        };
        let changes = state.changes.get_or_insert_with(|| {
            let (sender, mut changes) = mpsc::unbounded_channel::<RunRecord>();
            let on_change = on_change.clone();
            tokio::spawn(async move {
                while let Some(run) = changes.recv().await {
                    if catch_unwind(AssertUnwindSafe(|| on_change(&run))).is_err() {
                        tracing::error!(run = %run.id, "the host's on_change panicked");
                    }
                }
            });
            sender
        });
        let _ = changes.send(run.clone());
    }

    /// Starts a task for every running step that has none.
    fn run_steps(&self, state: &mut State, run: &RunRecord) {
        for step in run
            .steps
            .iter()
            .filter(|step| step.state == StepState::Running)
        {
            let key = (run.id.clone(), step.id.clone(), step.attempt);
            if state.tasks.contains_key(&key) {
                continue;
            }
            let Some(ctx) = context(run, step) else {
                continue;
            };
            let step_type = self.types.get(&ctx.step.kind).cloned();
            let work = tokio::spawn(async move {
                match step_type {
                    Some(step_type) => step_type.run(ctx).await,
                    // A run from before a restart, whose step type the host no longer registers.
                    None => Err(StepError::new(format!(
                        "no step type named {} is registered",
                        ctx.step.kind
                    ))),
                }
            });
            let (alive, ended) = watch::channel(());
            let abort = work.abort_handle();
            state.tasks.insert(key.clone(), Task { abort, ended });
            let engine = self.clone();
            tokio::spawn(async move {
                // Dropped when this task ends: `run` is over and its result is dealt with.
                let _alive = alive;
                let result = match work.await {
                    Ok(result) => result,
                    Err(error) if error.is_panic() => Err(StepError::new("the step type panicked")),
                    // Cancelled: `cancel_steps` has saved that.
                    Err(_) => {
                        engine.lock().tasks.remove(&key);
                        return;
                    }
                };
                // One busy database must not lose the result.
                for tries_left in (0..SAVE_TRIES).rev() {
                    let Err(error) = engine.finish(&key, result.clone(), tries_left == 0) else {
                        return;
                    };
                    let (run, step, _) = &key;
                    if tries_left == 0 {
                        // The step is still Running in the store and has no task now, so the
                        // next `recover` runs it again.
                        tracing::error!(%run, %step, %error, "the end of a workflow step was not saved");
                        return;
                    }
                    let trying = "the end of a workflow step was not saved; trying again";
                    tracing::warn!(%run, %step, %error, "{trying}");
                    tokio::time::sleep(SAVE_PAUSE).await;
                }
            });
        }
    }

    /// A step's `run` has returned. The step gives up its task when the result is saved, or
    /// when this was the last try.
    fn finish(
        &self,
        key: &TaskKey,
        result: Result<StepOutcome, StepError>,
        last_try: bool,
    ) -> Result<(), WorkflowError> {
        let mut state = self.lock();
        let saved = self.save_result(&mut state, key, result);
        if saved.is_ok() || last_try {
            state.tasks.remove(key);
        }
        saved
    }

    fn save_result(
        &self,
        state: &mut State,
        (run, step, attempt): &TaskKey,
        result: Result<StepOutcome, StepError>,
    ) -> Result<(), WorkflowError> {
        let Some(mut run) = self.store.load(run)? else {
            return Ok(());
        };
        let retry = run.workflow.step(step).map_or(0, |def| def.retry);
        let Some(record) = run.step_mut(step) else {
            return Ok(());
        };
        // Cancelled, or cancelled and retried, while `run` was returning.
        if record.state != StepState::Running || record.attempt != *attempt {
            return Ok(());
        }
        match result {
            Ok(StepOutcome::Done(output)) => {
                become_state(record, StepState::Done);
                record.output = Some(output);
            }
            Ok(StepOutcome::Skip(reason)) => {
                become_state(record, StepState::Skipped);
                record.output = Some(reason);
            }
            Err(error) => {
                let next = if *attempt <= retry {
                    StepState::Running
                } else {
                    StepState::Failed
                };
                become_state(record, next);
                record.error = Some(error.message);
            }
        }
        self.advance(state, &mut run)
    }

    async fn cancel_steps(&self, run: &RunId, only: Option<&StepId>) -> Result<(), WorkflowError> {
        // Each step is stopped by a task of its own, so the stopping does not end with this
        // future, and the lock is not held while a step type cancels.
        let stops: Vec<_> = {
            let mut state = self.lock();
            let mut run = self.loaded(run)?;
            if let Some(step) = only
                && run.step(step).is_none()
            {
                return Err(WorkflowError::StepNotFound(step.clone()));
            }
            let chosen = |step: &StepRecord| only.is_none_or(|only| *only == step.id);
            let mut changed = false;
            for step in run.steps.iter_mut().filter(|step| chosen(step)) {
                // A cancel of the whole run leaves the waiting steps to a later retry.
                let waits = step.state == StepState::Waiting && only.is_some();
                if step.state == StepState::Running || waits {
                    become_state(step, StepState::Cancelled);
                    changed = true;
                }
            }
            // An ended run is not saved or reported again.
            if changed {
                if only.is_none() {
                    run.state = RunState::Cancelled;
                }
                // Saved first: a step that is stopped but still Running in the store would
                // be left with no task.
                self.advance(&mut state, &mut run)?;
            }
            // Also the steps that an earlier call cancelled: their stop may not have reached
            // the outside work.
            let cancelled = |step: &&StepRecord| {
                chosen(step) && step.state == StepState::Cancelled && step.attempt > 0
            };
            run.steps
                .iter()
                .filter(cancelled)
                .filter_map(|step| {
                    let task = (run.id.clone(), step.id.clone(), step.attempt);
                    let ended = state.tasks.get(&task).map(|task| {
                        task.abort.abort();
                        task.ended.clone()
                    });
                    let ctx = context(&run, step)?;
                    let step_type = self.types.get(&ctx.step.kind)?.clone();
                    Some(tokio::spawn(async move {
                        // `abort` only asks. The step type is told to stop when `run` has
                        // really ended, so `run` can start nothing after it.
                        if let Some(mut ended) = ended {
                            while ended.changed().await.is_ok() {}
                        }
                        step_type.cancel(ctx).await;
                    }))
                })
                .collect()
        };
        for stop in stops {
            if let Err(error) = stop.await {
                tracing::error!(%run, %error, "a step type's cancel did not end");
            }
        }
        Ok(())
    }
}

/// Moves a step to a state of the table, with what belongs to it: the attempt and the times.
fn become_state(step: &mut StepRecord, next: StepState) {
    debug_assert!(step.state.may_become(next), "{:?} to {next:?}", step.state);
    step.state = next;
    match next {
        StepState::Running => {
            step.attempt += 1;
            step.started_at = Some(now());
            step.finished_at = None;
            step.output = None;
        }
        StepState::Waiting => step.finished_at = None,
        StepState::Done | StepState::Skipped => {
            step.error = None;
            step.finished_at = Some(now());
        }
        StepState::Failed | StepState::Cancelled => step.finished_at = Some(now()),
    }
}

/// Applies the table to the waiting steps, then the one rule of the run's state.
fn settle(run: &mut RunRecord) {
    // A skip can reach a step that the file lists before the skipped one, so go round again
    // after each.
    loop {
        let mut skipped = false;
        for i in 0..run.steps.len() {
            if run.steps[i].state != StepState::Waiting {
                continue;
            }
            let Some(def) = run.workflow.step(&run.steps[i].id) else {
                continue;
            };
            let state_of = |dep: &StepId| run.step(dep).map(|step| step.state);
            let skipped_dep = def
                .depends_on
                .iter()
                .find(|dep| state_of(dep) == Some(StepState::Skipped));
            if let Some(dep) = skipped_dep {
                let reason = format!("{dep} was skipped");
                become_state(&mut run.steps[i], StepState::Skipped);
                run.steps[i].output = Some(reason);
                skipped = true;
            } else if def
                .depends_on
                .iter()
                .all(|dep| state_of(dep) == Some(StepState::Done))
            {
                become_state(&mut run.steps[i], StepState::Running);
                run.steps[i].error = None;
            }
        }
        if !skipped {
            break;
        }
    }
    // After the loop a step that can start is Running.
    let ended = |step: &StepRecord| matches!(step.state, StepState::Done | StepState::Skipped);
    run.state = if run
        .steps
        .iter()
        .any(|step| step.state == StepState::Running)
    {
        RunState::Running
    } else if run.steps.iter().all(ended) {
        RunState::Done
    } else if run.state == RunState::Cancelled {
        RunState::Cancelled
    } else {
        RunState::Failed
    };
    if run.state == RunState::Running {
        run.finished_at = None;
        run.acknowledged = false;
    } else if run.finished_at.is_none() {
        run.finished_at = Some(now());
    }
}

fn context(run: &RunRecord, step: &StepRecord) -> Option<StepContext> {
    let def = run.workflow.step(&step.id)?;
    let outputs = def
        .depends_on
        .iter()
        .filter_map(|dep| Some((dep.clone(), run.step(dep)?.output.clone()?)))
        .collect();
    Some(StepContext {
        run_id: run.id.clone(),
        step: def.clone(),
        attempt: step.attempt,
        input: run.input.clone(),
        origin: run.origin.clone(),
        outputs,
    })
}
