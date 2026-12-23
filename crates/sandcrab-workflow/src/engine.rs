//! Runs workflows: applies the state table, saves every change, and keeps one task per
//! running step.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::task::AbortHandle;

use crate::record::{RunFilter, RunId, RunRecord, RunState, StepRecord, StepState, now};
use crate::step::{Condition, StepContext, StepError, StepOutcome, StepType};
use crate::store::WorkflowStore;
use crate::workflow::{StepId, Workflow, WorkflowError};

/// The task of each running step. Its lock is the engine's one lock: every change of a run is
/// read, applied and saved while it is held.
type Tasks = HashMap<(RunId, StepId), AbortHandle>;

/// What a host gives [`Engine::on_change`].
pub type OnChange = Arc<dyn Fn(&RunRecord) + Send + Sync>;

/// Use one engine for a store: two would each run the steps.
#[derive(Clone)]
pub struct Engine {
    store: Arc<dyn WorkflowStore>,
    types: HashMap<String, Arc<dyn StepType>>,
    on_change: Option<OnChange>,
    tasks: Arc<Mutex<Tasks>>,
}

impl Engine {
    /// An engine that knows the `condition` step.
    pub fn new(store: Arc<dyn WorkflowStore>) -> Self {
        let engine = Self {
            store,
            types: HashMap::new(),
            on_change: None,
            tasks: Arc::default(),
        };
        engine.step_type("condition", Arc::new(Condition))
    }

    /// Registers a step type under the name that a workflow's `type` uses.
    pub fn step_type(mut self, name: &str, step: Arc<dyn StepType>) -> Self {
        self.types.insert(name.to_string(), step);
        self
    }

    /// Called after every saved change of a run's state or steps (so not after
    /// [`Engine::acknowledge`]), in order. The host updates its screen and reacts to the end. The engine holds its lock during the call: keep it short, and do not
    /// call the engine from it, except to read ([`Engine::run`], [`Engine::runs`]).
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

    /// Cancels every step of a running run that is running or waiting. Does nothing to a run
    /// that has ended.
    pub async fn cancel(&self, run: &RunId) -> Result<(), WorkflowError> {
        self.cancel_steps(run, None).await
    }

    /// Cancels one step, if it is running or waiting. The steps that depend on it stay
    /// waiting, and the rest of the run goes on.
    pub async fn cancel_step(&self, run: &RunId, step: &StepId) -> Result<(), WorkflowError> {
        self.cancel_steps(run, Some(step)).await
    }

    /// Retry by hand of a step that failed or was cancelled. A run that had ended is running
    /// again, and is no longer acknowledged.
    pub async fn retry(&self, run: &RunId, step: &StepId) -> Result<(), WorkflowError> {
        let mut tasks = self.lock();
        let mut run = self.loaded(run)?;
        let record = run
            .step_mut(step)
            .ok_or_else(|| WorkflowError::StepNotFound(step.clone()))?;
        if !matches!(record.state, StepState::Failed | StepState::Cancelled) {
            return Err(WorkflowError::NotRetryable(step.clone()));
        }
        become_state(record, StepState::Waiting);
        self.advance(&mut tasks, &mut run)
    }

    /// Call once when the host starts: runs every step again that was running when the host
    /// stopped, with the same attempt and so the same key, then goes on.
    pub async fn recover(&self) -> Result<(), WorkflowError> {
        let mut tasks = self.lock();
        let unfinished = RunFilter {
            unfinished: true,
            ..RunFilter::default()
        };
        for run in self.store.list(&unfinished)? {
            self.run_steps(&mut tasks, &run);
        }
        Ok(())
    }

    pub fn run(&self, id: &RunId) -> Result<Option<RunRecord>, WorkflowError> {
        Ok(self.store.load(id)?)
    }

    pub fn runs(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, WorkflowError> {
        Ok(self.store.list(filter)?)
    }

    /// The host has reacted to the end of the run: it leaves the `unacknowledged` list.
    pub fn acknowledge(&self, id: &RunId) -> Result<(), WorkflowError> {
        let _tasks = self.lock();
        let mut run = self.loaded(id)?;
        if run.state == RunState::Running {
            return Err(WorkflowError::StillRunning(id.clone()));
        }
        run.acknowledged = true;
        Ok(self.store.save(&run)?)
    }

    fn lock(&self) -> MutexGuard<'_, Tasks> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn loaded(&self, id: &RunId) -> Result<RunRecord, WorkflowError> {
        self.store
            .load(id)?
            .ok_or_else(|| WorkflowError::RunNotFound(id.clone()))
    }

    /// The one way a run changes: applies the state table to a run that the caller has
    /// changed, saves it, tells the host, and gives every running step its task.
    fn advance(&self, tasks: &mut Tasks, run: &mut RunRecord) -> Result<(), WorkflowError> {
        settle(run);
        self.store.save(run)?;
        if let Some(on_change) = &self.on_change {
            on_change(run);
        }
        self.run_steps(tasks, run);
        Ok(())
    }

    /// Starts a task for every running step that has none.
    fn run_steps(&self, tasks: &mut Tasks, run: &RunRecord) {
        for step in run
            .steps
            .iter()
            .filter(|step| step.state == StepState::Running)
        {
            let key = (run.id.clone(), step.id.clone());
            if tasks.contains_key(&key) {
                continue;
            }
            let Some(ctx) = context(run, step) else {
                continue;
            };
            let step_type = self.types.get(&ctx.step.kind).cloned();
            let attempt = step.attempt;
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
            tasks.insert(key.clone(), work.abort_handle());
            let engine = self.clone();
            tokio::spawn(async move {
                let result = match work.await {
                    Ok(result) => result,
                    Err(error) if error.is_panic() => Err(StepError::new("the step type panicked")),
                    // Cancelled: `cancel_steps` has saved that.
                    Err(_) => return,
                };
                let (run, step) = key;
                if let Err(error) = engine.finish(&run, &step, attempt, result) {
                    // The step is still Running in the store, so the next `recover` runs it again.
                    tracing::error!(%run, %step, %error, "the end of a workflow step was not saved");
                }
            });
        }
    }

    /// A step's `run` has returned.
    fn finish(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: u32,
        result: Result<StepOutcome, StepError>,
    ) -> Result<(), WorkflowError> {
        let mut tasks = self.lock();
        let Some(mut run) = self.store.load(run)? else {
            return Ok(());
        };
        let retry = run.workflow.step(step).map_or(0, |def| def.retry);
        let key = (run.id.clone(), step.clone());
        let Some(record) = run.step_mut(step) else {
            return Ok(());
        };
        // Cancelled, or cancelled and retried, while `run` was returning.
        if record.state != StepState::Running || record.attempt != attempt {
            return Ok(());
        }
        tasks.remove(&key);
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
                let next = if attempt <= retry {
                    StepState::Running
                } else {
                    StepState::Failed
                };
                become_state(record, next);
                record.error = Some(error.message);
            }
        }
        self.advance(&mut tasks, &mut run)
    }

    async fn cancel_steps(&self, run: &RunId, only: Option<&StepId>) -> Result<(), WorkflowError> {
        // The lock is not held while a step type cancels: that can take long.
        let stopped = {
            let mut tasks = self.lock();
            let mut run = self.loaded(run)?;
            match only {
                Some(step) if run.step(step).is_none() => {
                    return Err(WorkflowError::StepNotFound(step.clone()));
                }
                None if run.state != RunState::Running => return Ok(()),
                _ => {}
            }
            let mut stopped = Vec::new();
            for i in 0..run.steps.len() {
                let step = &run.steps[i];
                let chosen = only.is_none_or(|only| *only == step.id);
                if !chosen || !matches!(step.state, StepState::Running | StepState::Waiting) {
                    continue;
                }
                if step.state == StepState::Running {
                    if let Some(task) = tasks.remove(&(run.id.clone(), step.id.clone())) {
                        task.abort();
                    }
                    let ctx = context(&run, step);
                    if let Some(ctx) = ctx
                        && let Some(step_type) = self.types.get(&ctx.step.kind)
                    {
                        stopped.push((step_type.clone(), ctx));
                    }
                }
                become_state(&mut run.steps[i], StepState::Cancelled);
            }
            if only.is_none() {
                run.state = RunState::Cancelled;
            }
            self.advance(&mut tasks, &mut run)?;
            stopped
        };
        for (step_type, ctx) in stopped {
            step_type.cancel(ctx).await;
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
