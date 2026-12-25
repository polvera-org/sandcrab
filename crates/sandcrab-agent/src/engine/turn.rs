//! The agent loop of one session: prompt → model → tool calls (in parallel, in the sandbox)
//! → tool results → model … until `end_turn` or the turn limit.
//!
//! History is append-only, so cached prefixes and thinking blocks stay valid across
//! requests, with four bounded exceptions, each of which keeps the history sendable (and
//! each of which the session store records, see [`Session::commit`]):
//!
//! - **compaction**: before the conversation reaches the end of the model's context
//!   window, it is compacted at a trigger: old tool results are stubbed, the older part
//!   is summarised when stubbing is not enough, and as a last resort the oldest rounds
//!   are dropped (see [`Session::compact`] and [`super::compact`]);
//! - **image elision**: past [`media::MAX_IMAGES_IN_HISTORY`] image blocks, the oldest are
//!   replaced by text placeholders (see [`Session::bound_images`]);
//! - **image rejection recovery**: if the API rejects a request over an image, the images
//!   are replaced by a note and the request is retried once;
//! - **rollback**: a turn the API rejects outright is removed, so one bad request does not
//!   fail every later turn.
//!
//! Every edit of an earlier message also strips the `thinking` blocks that follow it (see
//! [`strip_thinking_from`]): models with preserved thinking reject a thinking block whose
//! preceding history changed.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::budget::{Budget, TurnGuard};
use super::caller::{PendingCallerCalls, answer_of};
use super::compact::{MAX_TOKENS_CONTINUE, summary_text};
use super::context::{ContextConfig, ContextUsage, cap_result};
use super::exec::{CancelToken, IdleStop, ToolCallRef, ToolExecutor};
use super::history::{
    History, count_images, echo_content, replace_images, short, strip_thinking_from,
    unanswered_calls,
};
use super::journal::JournalService;
use super::timing::{Clock, StepTimings, ToolTiming, TurnTimings};
use super::{
    CompactReason, Emitter, EngineConfig, EngineStopped, EventKind, IDLE_RESTART_NOTE, InFlight,
    Notice, RESUME_NOTE, SandboxStopReason, Steered, TurnOutcome,
};
use crate::cost::UsageTotals;
use crate::llm::{ErrorClass, LlmClient, LlmError, LlmEvent, Request, Response, Usage};
use crate::media;
use crate::ports::context::{
    AppendedGroup, CompactionPlan, CompactionRequest, ContextProvider, HOST_COMPACTION_FULL,
    NativeContextProvider, PrepareReason, PrepareRequest, Prepared,
};
use crate::ports::engine::{
    AgentEngine, CompletedStepQueue, CompletedSteps, EngineCapabilities, NativeTurn, StepAck,
    TurnCx, TurnInput, TurnResult, completed_steps,
};
use crate::store::{Compaction, Record, StepRecord, TurnRecord, now_ts};
use crate::tools::ToolOutcome;

const MAX_TOKENS_TOOL: &str = "Your response hit the max_tokens limit while writing this tool \
    call, so it was not run. Split the work into smaller steps (for example, write a large file \
    in several parts using file_write with append: true).";

/// `(id, name, input)` of a `tool_use` block.
type Call = (String, String, Value);

/// The messages ([`super::Op::Steer`]) that wait for the running turn to take them.
pub(crate) type WaitingSteers = Arc<Mutex<Vec<(String, oneshot::Sender<Steered>)>>>;

/// How a running turn is told to stop.
pub(crate) struct TurnStop {
    /// The turn is cancelled: drop the model stream, stop the tool calls. Every tool call
    /// gets a clone.
    pub(crate) cancel: CancelToken,
    /// Do not wait for the tool calls to confirm (a second cancel, or the session closes).
    pub(crate) force: CancelToken,
}

/// Resolves at `deadline`, or as soon as the wait itself is called off.
async fn give_up(deadline: Option<tokio::time::Instant>, force: &CancelToken) {
    match deadline {
        Some(at) => tokio::select! {
            () = tokio::time::sleep_until(at) => {}
            () = force.cancelled() => {}
        },
        None => std::future::pending().await,
    }
}

/// Resolves at `deadline`; never when there is none.
async fn wait_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The result of a tool call that a resumed journal shows as started and never answered.
const PROCESS_STOPPED: &str = "the agent process stopped while this tool call was running; \
    whether it ran, and how far it got, is not known. Check the state before repeating it";

const NOT_STARTED: &str = "the user interrupted the turn before this tool call started; \
    it was not run";
const ABANDONED: &str = "the user interrupted this tool call; it did not stop in time and \
    was abandoned (its effects are unknown)";

/// The state one session task owns.
pub(crate) struct Session {
    compaction: Arc<tokio::sync::RwLock<()>>,
    llm: Arc<dyn LlmClient>,
    exec: Arc<dyn ToolExecutor>,
    system: String,
    tools: Vec<Value>,
    deferred: Option<Arc<crate::catalog::ToolCatalog>>,
    history: History,
    /// The outgoing view of the next request ([`Prepared::View`]), if one was prepared.
    /// It changes that request only: never the canonical history.
    view: Option<Vec<Value>>,
    max_turns: u32,
    usage: UsageTotals,
    /// The session's journal service: its one writer, its background flush and its
    /// failure latch. The session task keeps a clone to record completed steps while a
    /// turn runs.
    journal: JournalService,
    preamble: Vec<String>,
    prompt_notes: Vec<String>,
    out: Arc<Emitter>,
    turns: u64,
    cancel_wait: Duration,
    /// What kind of model failure ended the running turn, for [`EventKind::TurnFinished`].
    failure: Option<ErrorClass>,
    /// The context numbers the transforms that are still here read (a transitional copy:
    /// the provider owns the policy, see [`ContextProvider`]).
    ctx: ContextConfig,
    /// The context policy of this session: sizing, triggers and the outgoing request view.
    context: Box<dyn ContextProvider>,
    budget: Budget,
    /// What the running turn has spent.
    guard: TurnGuard,
    /// Where the running turn's messages start: what a rollback removes. A compaction
    /// moves it to the end of the compacted history.
    turn_start: usize,
    /// Time compactions took since the last step's marks were closed.
    compact_us: u64,
    /// The note that a cost cap cannot be enforced was given.
    cost_warned: bool,
    /// Tools the caller runs ([`EngineConfig::caller_tools`]).
    caller_tools: HashSet<String>,
    caller_tool_timeout: Duration,
    /// Their calls that wait for an answer.
    pending: Arc<PendingCallerCalls>,
    steers: WaitingSteers,
    /// A lazy executor's sandbox ([`ToolExecutor::is_lazy`]): asked for since the last
    /// idle stop, and the id last reported in [`EventKind::SandboxReady`].
    sandbox: LazySandbox,
    /// A substituted engine ([`crate::ports::engine::EngineServices`]): turns run through
    /// it instead of the native loop. Chosen when the session opens, never switched.
    engine: Option<Arc<dyn AgentEngine>>,
}

#[derive(Debug, Default)]
struct LazySandbox {
    asked: bool,
    reported: Option<String>,
}

/// What ended a model request.
enum Reply {
    Cancelled {
        blocks: usize,
    },
    Failed(LlmError),
    Message(Box<Response>),
    /// The prompt's retry budget is used up.
    Budget(String),
}

/// How a substituted engine's turn ended, as the session supervises it.
enum EngineEnd {
    Returned(TurnResult),
    Panicked(Box<dyn std::any::Any + Send>),
    /// The future was dropped: a second cancel, a close, or the cancel grace ran out.
    Forced,
}

/// Drive the native turn while the session records its completed steps, and report how it
/// ended.
///
/// The native loop honours the stop tokens itself (it is where the cancel grace comes
/// from), so its future is never dropped here: that would lose the results it records.
/// Completed steps are written and acknowledged while it runs. Once the turn is cancelled
/// hard (a close, a second cancel) the queue is dropped: pending acknowledgements are
/// cancelled, so a step waiting on one stops instead of hanging the turn.
async fn drive_native<F>(
    fut: &mut F,
    mut queue: Option<CompletedStepQueue>,
    journal: &JournalService,
    out: &Emitter,
    force: &CancelToken,
) -> EngineEnd
where
    F: std::future::Future<Output = Result<TurnResult, Box<dyn std::any::Any + Send>>> + Unpin,
{
    let mut stop_queue = false;
    loop {
        if stop_queue {
            queue = None;
        }
        tokio::select! {
            biased;
            r = &mut *fut => break match r {
                Ok(result) => EngineEnd::Returned(result),
                Err(payload) => EngineEnd::Panicked(payload),
            },
            () = force.cancelled(), if !stop_queue => stop_queue = true,
            step = async {
                match &mut queue {
                    Some(queue) => queue.next().await,
                    None => std::future::pending().await,
                }
            } => match step {
                Some(step) => journal.record_completed(out, step),
                None => stop_queue = true,
            },
        }
    }
}

/// Why a compaction did not happen. The conversation is unchanged.
enum CompactFail {
    /// There is nothing old enough to summarise.
    Nothing,
    Cancelled,
    Budget(String),
    Failed(String),
}

impl Session {
    pub(crate) fn new(
        cfg: EngineConfig,
        out: Arc<Emitter>,
        compaction: Arc<tokio::sync::RwLock<()>>,
    ) -> Self {
        Self::assemble(cfg, out, compaction, None, None)
    }

    /// A session with the services of [`crate::ports::engine::EngineServices`] chosen by
    /// the caller: its engine and its context policy (`None`: the native ones).
    pub(crate) fn assemble(
        cfg: EngineConfig,
        out: Arc<Emitter>,
        compaction: Arc<tokio::sync::RwLock<()>>,
        context: Option<Box<dyn ContextProvider>>,
        engine: Option<Arc<dyn AgentEngine>>,
    ) -> Self {
        // A resumed conversation is what the store holds already.
        let mut history = History::stored(cfg.history);
        // A journal that stops inside a round of tool calls (the process died there): the
        // calls are answered as interrupted, so the history can be sent again and the
        // model knows what it cannot rely on. Written with the next record.
        let open = unanswered_calls(history.as_slice());
        if !open.is_empty() {
            let blocks: Vec<Value> = open
                .iter()
                .map(|(id, name)| {
                    ToolOutcome::harness_error(
                        id,
                        name,
                        Value::Null,
                        "interrupted",
                        PROCESS_STOPPED,
                    )
                    .result_block()
                })
                .collect();
            history.push(json!({"role": "user", "content": blocks}));
        }
        let context = match context {
            Some(context) => context,
            None => Box::new(NativeContextProvider::new(
                cfg.context.clone(),
                &cfg.system,
                &cfg.tools,
            )),
        };
        Self {
            compaction,
            context,
            ctx: cfg.context,
            budget: cfg.budget,
            guard: TurnGuard::new(),
            turn_start: 0,
            compact_us: 0,
            cost_warned: false,
            llm: cfg.llm,
            exec: cfg.exec,
            system: cfg.system,
            tools: cfg.tools,
            deferred: cfg.deferred,
            history,
            view: None,
            max_turns: cfg.max_turns.max(1),
            usage: cfg.usage,
            journal: JournalService::new(cfg.store.map(super::SessionStorage::into_journal)),
            preamble: cfg.preamble.into_iter().filter(|p| !p.is_empty()).collect(),
            prompt_notes: cfg
                .prompt_notes
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect(),
            out,
            turns: cfg.turns,
            cancel_wait: cfg.cancel_wait,
            failure: None,
            caller_tools: cfg.caller_tools,
            caller_tool_timeout: cfg.caller_tool_timeout,
            pending: Arc::default(),
            steers: WaitingSteers::default(),
            sandbox: LazySandbox::default(),
            engine,
        }
    }

    /// A lazy executor's sandbox may be up: there is something an idle stop would stop.
    pub(crate) fn sandbox_active(&self) -> bool {
        self.sandbox.asked
    }

    /// Stop the lazy executor's sandbox between turns ([`EngineConfig::sandbox_idle_timeout`]).
    /// Unless what it stopped was never reported (and so never used), the next prompt says
    /// the sandbox may be new; the next call that needs one reports the one it gets. A
    /// sandbox still starting is not stopped, and stays the session's to stop: the caller
    /// counts the idle time again.
    pub(crate) async fn stop_idle_sandbox(&mut self) {
        let stopped = self.exec.stop_idle().await;
        if stopped == Ok(IdleStop::Starting) {
            return;
        }
        let reported = std::mem::take(&mut self.sandbox).reported;
        match stopped {
            Ok(IdleStop::Nothing | IdleStop::Starting) => return,
            // Started for a turn that was cancelled before it got it: no call ran in it and
            // no event named it, so there is nothing to tell.
            Ok(IdleStop::Stopped(id)) if reported.as_deref() != Some(id.as_str()) => return,
            Ok(IdleStop::Stopped(id)) => self.emit(EventKind::SandboxStopped {
                id,
                reason: SandboxStopReason::Idle,
            }),
            Err(e) => self.emit(EventKind::Error {
                message: format!("stopping the idle sandbox: {e}"),
            }),
        }
        // A note not yet sent (a resume's) already says as much.
        if !self
            .prompt_notes
            .iter()
            .any(|n| n == IDLE_RESTART_NOTE || n == RESUME_NOTE)
        {
            self.prompt_notes.push(IDLE_RESTART_NOTE.to_owned());
        }
    }

    /// Where answers to caller tool calls go ([`super::Op::ToolResult`]).
    pub(crate) fn caller_calls(&self) -> Arc<PendingCallerCalls> {
        self.pending.clone()
    }

    /// Where messages for the running turn go ([`super::Op::Steer`]).
    pub(crate) fn steers(&self) -> WaitingSteers {
        self.steers.clone()
    }

    /// Does the session's engine take messages during a turn?
    pub(crate) fn can_steer(&self) -> bool {
        let engine = self.engine.as_deref().unwrap_or(&NativeAgentEngine);
        engine.capabilities().steering
    }

    pub(crate) fn messages(&self) -> &[Value] {
        self.history.as_slice()
    }

    /// The session's journal service: the one writer, shared with the session task.
    pub(crate) fn journal(&self) -> &JournalService {
        &self.journal
    }

    /// Append a record that does not borrow the history (a reset or end record).
    fn append(&self, record: &Record<'_>) {
        self.journal.append(&self.out, record);
    }

    /// The journal record of the history as it is now, as one `step` record: "keep
    /// `base` messages, then these". `None`: nothing changed since the last record.
    ///
    /// The messages are copied: the record outlives this turn's borrow of the history
    /// when it is handed to the session task through the completed-step queue.
    fn step_record(
        &self,
        step: u32,
        compaction: Option<Compaction>,
    ) -> Option<StepRecord<'static>> {
        let (base, messages) = self.history.pending();
        if messages.is_empty() && base == self.history.len() && compaction.is_none() {
            return None;
        }
        Some(StepRecord {
            ts: now_ts(),
            turn: self.turns,
            step,
            model: self.llm.model().to_owned(),
            base,
            messages: std::borrow::Cow::Owned(messages.to_vec()),
            totals: self.usage.clone(),
            compaction,
            provider: None,
        })
    }

    /// Bring the journal up to date with the history inside a turn, as one `step` record.
    /// Called whenever the history reached a state worth keeping: after an assistant
    /// message, after a round of tool results.
    ///
    /// This is on the turn's hot path, so it is one `write` of what changed since the last
    /// record (not of the history) and no wait for the disk: the record is in the file at
    /// once, which is what a killed or crashed process leaves behind, and its `fdatasync`
    /// runs off this task in the journal service ([`JournalService`]).
    ///
    /// A state between an assistant message and its tool results is written on purpose:
    /// a resume answers the open calls as interrupted ([`Session::new`]).
    fn journal_step(&mut self, step: u32) {
        self.write_journal(step, None);
    }

    fn write_journal(&mut self, step: u32, compaction: Option<Compaction>) {
        let Some(record) = self.step_record(step, compaction) else {
            return;
        };
        if self.journal.write_step(&self.out, record) {
            self.history.mark_stored();
        }
    }

    /// A completed step: its record goes to the session task (the journal's one writer)
    /// through the bounded queue, and the turn waits for the acknowledgement before it
    /// goes on, so the journal never falls behind the conversation.
    ///
    /// A session that is closing cancels the acknowledgement: the turn goes on, and its
    /// turn record writes what is left.
    async fn complete_step(&mut self, step: u32, steps: &CompletedSteps) {
        let Some(record) = self.step_record(step, None) else {
            return;
        };
        match steps.complete(record).await {
            Ok(StepAck::Recorded) => self.history.mark_stored(),
            Ok(StepAck::NotSaved) | Err(EngineStopped) => {}
        }
    }

    /// Close the turn in the journal, as one `turn` record: what the steps have not
    /// written yet (after a rollback, a smaller `base`), the outcome, the usage and the
    /// timing marks, followed by `fdatasync`. When this returns the whole turn is on disk.
    fn commit(
        &mut self,
        turn: u64,
        started: String,
        outcome: &TurnOutcome,
        in_flight: Option<&InFlight>,
        usage: Usage,
        timings: &TurnTimings,
    ) {
        let (base, messages) = self.history.pending();
        let record = Record::Turn(TurnRecord {
            ts: now_ts(),
            started,
            turn,
            model: self.llm.model().to_owned(),
            base,
            messages: std::borrow::Cow::Borrowed(messages),
            outcome: outcome.clone(),
            in_flight: in_flight.cloned(),
            usage,
            totals: self.usage.clone(),
            timings: timings.clone(),
        });
        if self.journal.append(&self.out, &record) {
            self.history.mark_stored();
        }
    }

    fn emit(&self, kind: EventKind) {
        self.out.emit(kind);
    }

    fn notice(&self, n: Notice) {
        self.emit(EventKind::Notice(n));
    }

    /// The session is closing.
    pub(crate) fn end(&mut self) {
        // A session that never got an answer has no journal, and gets none now.
        if self.journal.started() {
            let record = Record::End {
                ts: now_ts(),
                turns: self.turns,
                totals: self.usage.clone(),
            };
            self.append(&record);
        }
        self.context.close();
    }

    /// Forget the conversation (same sandbox, same workspace contents).
    pub(crate) fn reset(&mut self) {
        self.history.clear();
        self.appended(0);
        self.context.reset();
        if self.journal.started() {
            self.append(&Record::Reset { ts: now_ts() });
        }
    }

    /// Run one user turn to completion: `TurnStarted` … `TurnFinished`.
    ///
    /// Every turn goes through [`Self::run_engine_turn`]: the native loop is the default
    /// [`AgentEngine`] ([`NativeAgentEngine`]), a substituted one runs instead when the
    /// session was assembled with it. The engine is chosen when the session opens.
    pub(crate) async fn run_turn(&mut self, prompt: Option<String>, stop: &TurnStop) {
        if prompt.is_none() && self.messages().last().is_none_or(|m| m["role"] != "user") {
            self.emit(EventKind::Error {
                message: "`continue` rejected: history must end in a user message".into(),
            });
            return;
        }
        let input = prompt.map_or(TurnInput::Continue, TurnInput::Prompt);
        match self.engine.clone() {
            Some(engine) => self.run_engine_turn(engine, false, input, stop).await,
            None => {
                self.run_engine_turn(Arc::new(NativeAgentEngine), true, input, stop)
                    .await;
            }
        }
    }

    /// One indivisible session operation for both native and custom engines.
    pub(crate) async fn run_supervised_step(
        &mut self,
        input: &TurnInput,
        cancel: CancelToken,
        force: CancelToken,
        clock: &Clock,
        steps: &CompletedSteps,
        timings: &mut TurnTimings,
    ) -> Option<TurnResult> {
        let stop = TurnStop { cancel, force };
        if timings.steps.is_empty() {
            self.failure = None;
            self.guard = TurnGuard::new();
            self.context.begin_turn();
            self.compact_us = 0;
            self.turn_start = self.history.len();
            if let TurnInput::Prompt(prompt) = input {
                self.push_prompt(prompt.clone());
            }
        }
        let (outcome, in_flight) = self.next_step(&stop, clock, timings, steps).await?;
        timings.total_us = clock.now();
        Some(TurnResult {
            outcome,
            usage: Usage::default(),
            in_flight,
            failure: self.failure.take(),
            timings: Some(std::mem::take(timings)),
        })
    }

    /// Run one turn through an engine ([`AgentEngine`]): the session keeps admission, the
    /// event sequence, caller-result routing, the journal and the one terminal event; the
    /// engine is the turn.
    ///
    /// `native`: the engine is the native turn loop. It holds the session's turn state and
    /// enforces the cancel grace itself, so the session waits for it (a forced stop only
    /// stops what it waits for). A substituted engine only sees the validated path, and the
    /// session drops it once the cancel grace runs out.
    ///
    /// Supervision: a panic ends the turn here, with an error, and the session emits
    /// exactly one [`EventKind::TurnFinished`] either way. The journal record is written
    /// before it, as for the native loop.
    async fn run_engine_turn(
        &mut self,
        engine: Arc<dyn AgentEngine>,
        native: bool,
        input: TurnInput,
        stop: &TurnStop,
    ) {
        let name = input.name();
        if !self.caller_tools.is_empty() && !engine.capabilities().caller_tools {
            self.emit(EventKind::Error {
                message: format!(
                    "`{name}` rejected: the session's engine does not support caller tools"
                ),
            });
            return;
        }
        let clock = Clock::start();
        let started = now_ts();
        self.turns += 1;
        let turn = self.turns;
        self.emit(EventKind::TurnStarted { turn });
        let before = self.usage.total();
        let model = self.llm.model().to_owned();
        let (cancel_wait, caller_tool_timeout) = (self.cancel_wait, self.caller_tool_timeout);
        // Cloned before the turn future borrows the session: the session task
        // records completed steps through it while the turn runs.
        let journal = self.journal.clone();
        let end = {
            let (out, pending) = (self.out.clone(), self.pending.clone());
            let caller_tools = if native {
                HashSet::new()
            } else {
                self.caller_tools.clone()
            };
            let supervised = engine.uses_session_services();
            let snapshot = if supervised && !native {
                self.history.as_slice().to_vec()
            } else {
                Vec::new()
            };
            let (history, native_turn, mut queue) = if supervised {
                let (steps, queue) = completed_steps();
                (
                    snapshot.as_slice(),
                    Some(NativeTurn {
                        session: &mut *self,
                        clock,
                        timings: TurnTimings::default(),
                        steps,
                    }),
                    Some(queue),
                )
            } else {
                (self.history.as_slice(), None, None)
            };
            let mut cx = TurnCx::new(
                input,
                // The queue servicing keeps one: the emitter is shared, not moved.
                out.clone(),
                pending,
                caller_tools,
                model.clone(),
                history,
                native_turn,
                stop.cancel.clone(),
                stop.force.clone(),
                caller_tool_timeout,
            );
            // Include synchronous setup in the panic boundary too.
            let fut = std::panic::AssertUnwindSafe(async { engine.run_turn(&mut cx).await })
                .catch_unwind();
            tokio::pin!(fut);
            if native {
                drive_native(&mut fut, queue, &journal, &out, &stop.force).await
            } else {
                let cancel = stop.cancel.clone();
                let force = stop.force.clone();
                let mut cancel_seen = cancel.is_cancelled();
                let mut deadline = cancel_seen.then(|| tokio::time::Instant::now() + cancel_wait);
                loop {
                    tokio::select! {
                        biased;
                        r = &mut fut => break match r {
                            Ok(result) => EngineEnd::Returned(result),
                            Err(payload) => EngineEnd::Panicked(payload),
                        },
                        () = force.cancelled() => break EngineEnd::Forced,
                        step = async {
                            match &mut queue {
                                Some(q) => q.next().await,
                                None => std::future::pending().await,
                            }
                        } => match step {
                            Some(step) => journal.record_completed(&out, step),
                            None => queue = None,
                        },
                        () = cancel.cancelled(), if !cancel_seen => {
                            cancel_seen = true;
                            deadline = Some(tokio::time::Instant::now() + cancel_wait);
                        }
                        () = wait_until(deadline), if deadline.is_some() => break EngineEnd::Forced,
                    }
                }
            }
        };
        let (outcome, in_flight, failure, timings) = match end {
            EngineEnd::Returned(result) => {
                // The native loop already accounted its usage into the session.
                if !native {
                    self.usage.add(&model, &result.usage);
                }
                (
                    result.outcome,
                    result.in_flight,
                    result.failure,
                    result.timings,
                )
            }
            EngineEnd::Panicked(payload) => {
                let message = format!(
                    "the session's engine panicked: {}",
                    panic_message(&*payload)
                );
                self.emit(EventKind::Error {
                    message: message.clone(),
                });
                (TurnOutcome::Failed(message), None, None, None)
            }
            EngineEnd::Forced => (TurnOutcome::Interrupted, None, None, None),
        };
        let usage = usage_since(&self.usage.total(), &before);
        let timings = timings.unwrap_or_else(|| TurnTimings {
            total_us: clock.now(),
            ..TurnTimings::default()
        });
        self.commit(turn, started, &outcome, in_flight.as_ref(), usage, &timings);
        self.emit(EventKind::TurnFinished {
            turn,
            outcome,
            usage,
            timings,
            in_flight,
            failure,
        });
    }

    fn push_prompt(&mut self, prompt: String) {
        // What comes with the prompt goes in front of it as content blocks of the same
        // message: the system prompt, and with it the cached prefix, never changes.
        let mut blocks = Vec::new();
        if self.history.is_empty() {
            blocks.extend(
                self.preamble
                    .iter()
                    .map(|p| json!({"type": "text", "text": p})),
            );
        }
        blocks.extend(
            std::mem::take(&mut self.prompt_notes)
                .into_iter()
                .map(|note| json!({"type": "text", "text": note})),
        );
        let content = if blocks.is_empty() {
            json!(prompt)
        } else {
            blocks.push(json!({"type": "text", "text": prompt}));
            json!(blocks)
        };
        let at = self.history.len();
        self.history
            .push(json!({"role": "user", "content": content}));
        self.appended(at);
    }

    async fn next_step(
        &mut self,
        stop: &TurnStop,
        clock: &Clock,
        timings: &mut TurnTimings,
        steps: &CompletedSteps,
    ) -> Option<(TurnOutcome, Option<InFlight>)> {
        if timings.steps.len() < self.max_turns as usize {
            let step = timings.steps.len() as u32 + 1;
            timings.steps.push(StepTimings {
                step,
                start_us: clock.now(),
                ..StepTimings::default()
            });
            let (mut end, in_flight) = match self.before_request(step, stop).await {
                Some(end) => (Some(end.0), end.1),
                None => self.step(step, stop, clock, timings).await,
            };
            if self.take_steers(step, end.as_ref(), stop) {
                end = None;
            }
            // The step's tool results (or whatever else it left) are in the journal before
            // the next model request starts: the session task records them and
            // acknowledges, and the loop waits for that.
            if end.is_none() {
                self.complete_step(step, steps).await;
            }
            if let Some(t) = timings.steps.last_mut() {
                t.end_us = clock.now();
                t.compaction_us = std::mem::take(&mut self.compact_us);
            }
            return end.map(|outcome| (outcome, in_flight));
        }
        self.notice(Notice::MaxTurns {
            max: self.max_turns,
        });
        Some((TurnOutcome::MaxTurns, None))
    }

    /// After step `step`, which ended the turn with `end` or not: put the waiting steers in
    /// the history, if the turn goes on or can. `true`: at least one was taken, so another
    /// step has to follow.
    ///
    /// Nothing is taken when no request may follow (a cancel, the step limit, a used-up
    /// budget), nor after a paused answer, which has to be sent back as it is.
    fn take_steers(&mut self, step: u32, end: Option<&TurnOutcome>, stop: &TurnStop) -> bool {
        let boundary = match end {
            None => self.messages().last().is_some_and(|m| m["role"] == "user"),
            Some(outcome) => *outcome == TurnOutcome::Done,
        };
        if !boundary
            || step >= self.max_turns
            || stop.cancel.is_cancelled()
            || self.guard.exceeded(&self.budget).is_some()
        {
            return false;
        }
        let at = self.history.len();
        for (content, reply) in self.steers.lock().expect("lock").drain(..) {
            // Nobody waits for the answer any more: the caller took the message back.
            if reply.send(Steered::Taken).is_ok() {
                self.history
                    .push(json!({"role": "user", "content": content}));
            }
        }
        let taken = self.history.len() > at;
        if taken {
            self.appended(at);
            self.guard.redirected();
        }
        taken
    }

    /// How full the context window is with the conversation as it is.
    fn context_usage(&self) -> ContextUsage {
        self.context.usage(
            self.history.as_slice(),
            self.llm.model(),
            self.llm.context_window(),
        )
    }

    /// Tell the context provider what the canonical history now is from `position` on.
    fn appended(&mut self, position: usize) {
        self.context.on_append(AppendedGroup {
            position,
            messages: &self.history.as_slice()[position..],
        });
    }

    /// What is checked before every model request of a turn: the prompt's budget, and
    /// whether the conversation has to be compacted first. `Some`: the turn ends here.
    async fn before_request(
        &mut self,
        step: u32,
        stop: &TurnStop,
    ) -> Option<(TurnOutcome, Option<InFlight>)> {
        if let Some(msg) = self.guard.exceeded(&self.budget) {
            return Some(self.over_budget(msg));
        }
        if !self.cost_warned
            && let Some(model) = self.guard.unpriced(&self.budget)
        {
            self.cost_warned = true;
            self.emit(EventKind::Error {
                message: format!(
                    "the cost cap cannot be enforced: no price is known for model `{model}` and the server reports none"
                ),
            });
        }
        let c = self.context_usage();
        let revision = self.history.revision();
        let prepared = self.context.prepare(PrepareRequest {
            history: self.history.as_slice(),
            model: self.llm.model(),
            window: c.window,
            usable: self.ctx.usable(c.window),
            compact_at: self.ctx.compact_at(c.window),
            keep: self.ctx.keep_tokens(c.window),
            used: c.used.saturating_add(self.llm.pending_input_tokens()),
            revision,
            reason: PrepareReason::Request,
            compaction_disabled: self.ctx.compaction_disabled,
            stated_window: self.llm.context_window(),
        });
        match prepared {
            Prepared::AsIs => None,
            Prepared::View(view) => {
                self.view = Some(view);
                None
            }
            Prepared::Compact { reason } => {
                match self.compact(reason, stop, step, revision).await {
                    Ok(()) => None,
                    Err(CompactFail::Nothing) => {
                        self.context.on_compaction_failed();
                        None
                    }
                    Err(CompactFail::Failed(why)) => {
                        // The request is sent as it is: if it does not fit, the provider says so
                        // and that path ends the turn cleanly.
                        self.context.on_compaction_failed();
                        self.emit(EventKind::Error {
                            message: format!(
                                "the conversation could not be compacted ({why}); going on with all of it"
                            ),
                        });
                        None
                    }
                    Err(CompactFail::Cancelled) => Some((
                        TurnOutcome::Interrupted,
                        Some(InFlight::Model { step, blocks: 0 }),
                    )),
                    Err(CompactFail::Budget(msg)) => Some(self.over_budget(msg)),
                }
            }
            // Only a provider that knows better than the session returns this here: the
            // turn ends honestly rather than sending a request it knows cannot fit.
            Prepared::CannotFit { message } => {
                self.failure = Some(ErrorClass::ContextTooLong);
                self.emit(EventKind::Error {
                    message: message.clone(),
                });
                Some((TurnOutcome::ContextFull(message), None))
            }
        }
    }

    fn over_budget(&mut self, msg: String) -> (TurnOutcome, Option<InFlight>) {
        self.emit(EventKind::Error {
            message: format!("stopped at a limit of this prompt: {msg}"),
        });
        (TurnOutcome::BudgetExceeded(msg), None)
    }

    /// Count a model response: session totals, the turn's budget, the `Usage` event.
    /// `covers`: the leading messages of the history its prompt and answer are (`None`
    /// for a request that was not the conversation itself).
    fn account(&mut self, step: u32, resp: &Response, covers: Option<usize>) {
        let served = if resp.model.is_empty() {
            self.llm.model().to_owned()
        } else {
            resp.model.clone()
        };
        self.usage.add(&served, &resp.usage);
        self.guard.spent(&served, &resp.usage);
        self.context.on_usage(&served, &resp.usage, covers);
        self.emit(EventKind::Usage {
            step,
            model: served,
            usage: resp.usage,
            context: self.context_usage(),
        });
    }

    /// Reduce the conversation at a trigger, keeping the original history until a
    /// candidate fits. Only the summary attempt calls the model. `revision` is the history
    /// the provider prepared its decision on: a compaction of anything else is refused.
    async fn compact(
        &mut self,
        reason: CompactReason,
        stop: &TurnStop,
        step: u32,
        revision: u64,
    ) -> Result<(), CompactFail> {
        // A provider may propose compaction, but the session enforces ownership.
        if self.ctx.compaction_disabled {
            return Err(CompactFail::Nothing);
        }
        let began = Instant::now();
        let _exclusive = self.compaction.clone().write_owned().await;
        let res = self.compact_inner(reason, stop, step, revision).await;
        // A compaction that failed took its time too.
        self.compact_us += super::timing::us(began.elapsed());
        res
    }

    async fn compact_inner(
        &mut self,
        reason: CompactReason,
        stop: &TurnStop,
        step: u32,
        revision: u64,
    ) -> Result<(), CompactFail> {
        if self.history.revision() != revision {
            return Err(CompactFail::Failed(
                "the conversation changed after the compaction was prepared".into(),
            ));
        }
        let before = self.context_usage();
        let messages_before = self.history.len();
        // Inside a turn that has done something already: the work has to go on after the
        // compaction, and the rebuilt conversation says so. A compaction before the first
        // request of a turn ends with the user's new prompt, one on request with nothing
        // to continue.
        let mid_turn = reason != CompactReason::Manual && self.history.len() > self.turn_start + 1;
        let plan = self.context.plan_compaction(CompactionRequest {
            history: self.history.as_slice(),
            model: self.llm.model(),
            window: before.window,
            usable: self.ctx.usable(before.window),
            compact_at: self.ctx.compact_at(before.window),
            keep: self.ctx.keep_tokens(before.window),
            used: before.used,
            revision,
            reason,
            mid_turn,
            compaction_disabled: self.ctx.compaction_disabled,
        });
        if plan.is_nothing() {
            return Err(CompactFail::Nothing);
        }
        let plan_revision = plan.revision();
        // The provider chose what to summarise; the session makes the inference, through
        // its retry and clip path and against the same budget.
        let mut summary_err = None;
        let summary = if plan.needs_summary() {
            match self.request_summary(&plan, stop, step).await? {
                Ok(text) => Some(text),
                Err(why) => {
                    summary_err = Some(why);
                    None
                }
            }
        } else {
            None
        };
        let result = self.context.finish_compaction(plan, summary.as_deref());
        let (new, method) = match result.committed() {
            Ok((messages, method, _kept)) => (messages, method),
            Err(why) => {
                return Err(CompactFail::Failed(match summary_err {
                    Some(error) => format!("{error}; {why}"),
                    None => why,
                }));
            }
        };
        if self.history.revision() != plan_revision {
            return Err(CompactFail::Failed(
                "the conversation changed after the compaction was prepared".into(),
            ));
        }
        // An automatic trigger may run before the first request of a new turn. Persist
        // any pending originals before writing the replacement record.
        self.journal_step(step);
        self.history.replace(new);
        self.appended(0);
        self.context.on_commit(self.history.revision());
        self.turn_start = self.history.len();
        let after = self.context_usage();
        self.write_journal(
            step,
            Some(Compaction {
                reason: reason.as_str().to_owned(),
                method,
                messages_before,
                messages_after: self.history.len(),
                tokens_before: before.used,
                tokens_after: after.used,
            }),
        );
        self.emit(EventKind::Compacted {
            reason,
            method,
            messages_before,
            messages_after: self.history.len(),
            tokens_before: before.used,
            tokens_after: after.used,
            window: after.window,
        });
        Ok(())
    }

    async fn request_summary(
        &mut self,
        plan: &CompactionPlan,
        stop: &TurnStop,
        step: u32,
    ) -> Result<Result<String, String>, CompactFail> {
        let Some(summary) = plan.summary() else {
            return Ok(Err("the context provider planned no summary".into()));
        };
        let mut clipped = false;
        loop {
            let req = summary.messages(clipped);
            match self.summarise(&req, stop).await {
                Reply::Message(resp) => {
                    self.account(step, &resp, None);
                    return Ok(summary_text(&resp.content)
                        .ok_or_else(|| "the model returned no summary".into()));
                }
                Reply::Failed(e) if !clipped && e.class() == ErrorClass::ContextTooLong => {
                    clipped = true;
                }
                Reply::Failed(e) => return Ok(Err(e.to_string())),
                Reply::Cancelled { .. } => return Err(CompactFail::Cancelled),
                Reply::Budget(msg) => return Err(CompactFail::Budget(msg)),
            }
        }
    }

    /// [`Op::Compact`](super::Op::Compact): compact now, between turns.
    pub(crate) async fn run_compact(&mut self, stop: &TurnStop) {
        if self.ctx.compaction_disabled {
            self.emit(EventKind::Error {
                message: "compaction is owned by the host".into(),
            });
            return;
        }
        self.compact_us = 0;
        self.guard = TurnGuard::new();
        let c = self.context_usage();
        let revision = self.history.revision();
        let prepared = self.context.prepare(PrepareRequest {
            history: self.history.as_slice(),
            model: self.llm.model(),
            window: c.window,
            usable: self.ctx.usable(c.window),
            compact_at: self.ctx.compact_at(c.window),
            keep: self.ctx.keep_tokens(c.window),
            used: c.used,
            revision,
            reason: PrepareReason::Compact(CompactReason::Manual),
            compaction_disabled: self.ctx.compaction_disabled,
            stated_window: self.llm.context_window(),
        });
        let reason = match prepared {
            Prepared::Compact { reason } => reason,
            Prepared::CannotFit { message } => {
                self.emit(EventKind::Error { message });
                return;
            }
            Prepared::AsIs | Prepared::View(_) => {
                self.emit(EventKind::Error {
                    message: "nothing to compact: the context provider proposed no compaction"
                        .into(),
                });
                return;
            }
        };
        let message = match self.compact(reason, stop, 0, revision).await {
            Ok(()) => return,
            Err(CompactFail::Nothing) => {
                "nothing to compact: the conversation is too short to summarise".to_owned()
            }
            Err(CompactFail::Cancelled) => {
                "compaction cancelled: the conversation is unchanged".to_owned()
            }
            Err(CompactFail::Budget(why) | CompactFail::Failed(why)) => {
                format!("compaction failed, the conversation is unchanged: {why}")
            }
        };
        self.emit(EventKind::Error { message });
    }

    /// Send `messages` (a request for a summary) and wait for the answer. Only retries are
    /// reported to the front end.
    async fn summarise(&mut self, messages: &[Value], stop: &TurnStop) -> Reply {
        let mut stream = self.llm.send_summary(&Request {
            system: &self.system,
            tools: &self.tools,
            messages,
        });
        loop {
            let ev = tokio::select! {
                biased;
                () = stop.cancel.cancelled() => {
                    drop(stream);
                    return Reply::Cancelled { blocks: 0 };
                }
                ev = stream.next() => ev,
            };
            match ev {
                Some(Ok(LlmEvent::Retry {
                    attempt,
                    wait,
                    reason,
                })) => {
                    if let Some(msg) = self.guard.retried(&self.budget) {
                        drop(stream);
                        return Reply::Budget(msg);
                    }
                    self.emit(EventKind::Retry {
                        attempt,
                        wait,
                        reason,
                    });
                }
                Some(Ok(LlmEvent::Done(resp))) => return Reply::Message(resp),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Reply::Failed(e),
                None => {
                    return Reply::Failed(LlmError::Stream(
                        "the model stream ended without a result".into(),
                    ));
                }
            }
        }
    }

    /// One model request and its tool calls. `Some(outcome)` ends the turn.
    async fn step(
        &mut self,
        step: u32,
        stop: &TurnStop,
        clock: &Clock,
        timings: &mut TurnTimings,
    ) -> (Option<TurnOutcome>, Option<InFlight>) {
        let model = self.llm.model().to_owned();
        let mut block_stops: HashMap<String, u64> = HashMap::new();
        let mut retried = false;
        let mut compacted = false;
        // Why compacting after a "context too long" answer did not help.
        let mut not_compacted: Option<String> = None;
        let reply = loop {
            let t = timings.steps.last_mut().expect("step pushed");
            let r = self.request(stop, clock, t, &mut block_stops).await;
            match r {
                // One automatic retry per request, without the images.
                Reply::Failed(e) if !retried && e.class() == ErrorClass::ImageRejected => {
                    retried = true;
                    if self.drop_rejected_images(self.turn_start, &e) {
                        continue;
                    }
                    break Reply::Failed(e);
                }
                // The provider says the conversation is too long for the model: whatever
                // the window was taken to be, it is smaller. Compact and send again, once.
                Reply::Failed(e) if !compacted && e.class() == ErrorClass::ContextTooLong => {
                    compacted = true;
                    let c = self.context_usage();
                    let revision = self.history.revision();
                    let prepared = self.context.prepare(PrepareRequest {
                        history: self.history.as_slice(),
                        model: &model,
                        window: c.window,
                        usable: self.ctx.usable(c.window),
                        compact_at: self.ctx.compact_at(c.window),
                        keep: self.ctx.keep_tokens(c.window),
                        used: c.used,
                        revision,
                        reason: PrepareReason::Compact(CompactReason::Overflow),
                        compaction_disabled: self.ctx.compaction_disabled,
                        stated_window: self.llm.context_window(),
                    });
                    match prepared {
                        // The host owns compaction: nothing is removed, and the turn ends
                        // with the existing host-facing outcome.
                        Prepared::CannotFit { message } => {
                            self.failure = Some(ErrorClass::ContextTooLong);
                            let msg = format!("{message} The provider said: {e}");
                            self.emit(EventKind::Error {
                                message: msg.clone(),
                            });
                            return (Some(TurnOutcome::ContextFull(msg)), None);
                        }
                        Prepared::Compact { reason } => {
                            match self.compact(reason, stop, step, revision).await {
                                Ok(()) => continue,
                                Err(CompactFail::Cancelled) => {
                                    break Reply::Cancelled { blocks: 0 };
                                }
                                Err(CompactFail::Budget(msg)) => break Reply::Budget(msg),
                                Err(CompactFail::Nothing) => {
                                    not_compacted =
                                        Some("there is nothing left to summarise".into());
                                }
                                Err(CompactFail::Failed(why)) => not_compacted = Some(why),
                            }
                        }
                        // A provider that shrinks the request itself: send that view once.
                        Prepared::View(view) => {
                            self.view = Some(view);
                            continue;
                        }
                        Prepared::AsIs => {
                            not_compacted =
                                Some("the context provider proposed no compaction".into());
                        }
                    }
                    break Reply::Failed(e);
                }
                other => break other,
            }
        };
        let resp = match reply {
            Reply::Cancelled { blocks } => {
                return (
                    Some(TurnOutcome::Interrupted),
                    Some(InFlight::Model { step, blocks }),
                );
            }
            Reply::Budget(msg) => {
                let (outcome, in_flight) = self.over_budget(msg);
                return (Some(outcome), in_flight);
            }
            // Too long for the model even after compacting. The turn's finished rounds
            // stay (their effects in the sandbox are real, and they are in the journal);
            // the session goes on, and the outcome says what happened.
            Reply::Failed(e) if e.class() == ErrorClass::ContextTooLong => {
                self.failure = Some(ErrorClass::ContextTooLong);
                let why = match not_compacted {
                    Some(why) => format!("compacting it did not work: {why}"),
                    None => "it was compacted and is still too long".to_owned(),
                };
                let msg = format!(
                    "the conversation does not fit the model's context window, and {why}. Nothing was removed: what this turn did is kept. The provider said: {e}"
                );
                self.emit(EventKind::Error {
                    message: msg.clone(),
                });
                return (Some(TurnOutcome::ContextFull(msg)), None);
            }
            Reply::Failed(e) => {
                let msg = e.to_string();
                self.emit(EventKind::Error {
                    message: msg.clone(),
                });
                // Only a request the API refused as invalid is undone: sending it again
                // fails the same way. A key, a missing model, an empty account or a server
                // in trouble say nothing against the history, which stays.
                let class = e.class();
                self.failure = Some(class);
                match class {
                    ErrorClass::InvalidRequest => self.rollback(self.turn_start, false),
                    ErrorClass::ImageRejected => self.rollback(self.turn_start, true),
                    _ => {}
                }
                return (Some(TurnOutcome::Failed(msg)), None);
            }
            Reply::Message(r) => *r,
        };
        let content = echo_content(&resp.content);
        let calls: Vec<Call> = content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                (
                    b["id"].as_str().unwrap_or_default().to_owned(),
                    b["name"].as_str().unwrap_or_default().to_owned(),
                    b["input"].clone(),
                )
            })
            .collect();
        if !content.is_empty() {
            let at = self.history.len();
            self.history
                .push(json!({"role": "assistant", "content": content}));
            self.appended(at);
        }
        // The provider's count covers the request and this answer.
        self.account(step, &resp, Some(self.history.len()));
        // The prompt and the model's answer are in the journal before any tool runs.
        self.journal_step(step);

        let mut stop_reason = resp.stop_reason.as_deref().unwrap_or("end_turn");
        if stop_reason == "model_context_window_exceeded" {
            // The answer was cut where the window ended: handled like a cut at
            // `max_tokens`, after making room.
            // With compaction owned by the host there is no room to make: the turn ends
            // here, and calls in the cut answer are answered as not run (like a cut at
            // `max_tokens`), so the next prompt follows a sendable history.
            if self.ctx.compaction_disabled {
                if !calls.is_empty() {
                    let results = self.not_run(&calls, "max_tokens", MAX_TOKENS_TOOL);
                    self.push_results(&results);
                }
                self.failure = Some(ErrorClass::ContextTooLong);
                let msg = HOST_COMPACTION_FULL.to_owned();
                self.emit(EventKind::Error {
                    message: msg.clone(),
                });
                return (Some(TurnOutcome::ContextFull(msg)), None);
            }
            self.context.on_window_exceeded();
            stop_reason = "max_tokens";
        }
        match stop_reason {
            "refusal" => {
                if !calls.is_empty() {
                    let results =
                        self.not_run(&calls, "refused", "not run: the response was declined");
                    self.push_results(&results);
                }
                let category = resp
                    .stop_details
                    .as_ref()
                    .and_then(|d| d["category"].as_str())
                    .unwrap_or("unspecified")
                    .to_owned();
                self.notice(Notice::Refused { category });
                (Some(TurnOutcome::Refused), None)
            }
            "max_tokens" if !calls.is_empty() => {
                self.notice(Notice::MaxTokensToolTruncated);
                let results = self.not_run(&calls, "max_tokens", MAX_TOKENS_TOOL);
                self.push_results(&results);
                (None, None)
            }
            "max_tokens" => {
                self.notice(Notice::MaxTokensContinue);
                let at = self.history.len();
                self.history
                    .push(json!({"role": "user", "content": MAX_TOKENS_CONTINUE}));
                self.appended(at);
                (None, None)
            }
            "pause_turn" => (None, None),
            _ if !calls.is_empty() => {
                let t = timings.steps.last_mut().expect("step pushed");
                let (results, interrupted, lost) = self
                    .run_tools(
                        &calls,
                        &resp.invalid_tool_inputs,
                        stop,
                        clock,
                        t,
                        &block_stops,
                    )
                    .await;
                self.push_results(&results);
                if let Some((running, unconfirmed)) = interrupted {
                    return (
                        Some(TurnOutcome::Interrupted),
                        Some(InFlight::Tools {
                            step,
                            running,
                            unconfirmed,
                        }),
                    );
                }
                if let Some(msg) = lost.or_else(|| fatal_message(&results)) {
                    return (Some(TurnOutcome::SandboxLost(msg)), None);
                }
                if let Some(msg) = self.guard.round(&self.budget, &results) {
                    self.emit(EventKind::Error {
                        message: format!("stopped, the model is going in circles: {msg}"),
                    });
                    return (Some(TurnOutcome::LoopDetected(msg)), None);
                }
                (None, None)
            }
            _ => (Some(TurnOutcome::Done), None),
        }
    }

    /// Send the history and follow the stream to its end, forwarding progress as events.
    async fn request(
        &mut self,
        stop: &TurnStop,
        clock: &Clock,
        t: &mut StepTimings,
        block_stops: &mut HashMap<String, u64>,
    ) -> Reply {
        // The view the provider prepared for this request, if any: outgoing only.
        let view = self.view.take();
        let messages = view.as_deref().unwrap_or_else(|| self.history.as_slice());
        let mut stream = self.llm.send(&Request {
            system: &self.system,
            tools: &self.tools,
            messages,
        });
        let mut blocks = 0usize;
        let mut kinds: Vec<String> = Vec::new();
        loop {
            let ev = tokio::select! {
                biased;
                () = stop.cancel.cancelled() => {
                    // Dropping the stream aborts the request: nothing of it is kept.
                    drop(stream);
                    return Reply::Cancelled { blocks };
                }
                ev = stream.next() => ev,
            };
            let ev = match ev {
                Some(Ok(ev)) => ev,
                Some(Err(e)) => return Reply::Failed(e),
                None => {
                    return Reply::Failed(LlmError::Stream(
                        "the model stream ended without a result".into(),
                    ));
                }
            };
            match ev {
                LlmEvent::RequestSent => {
                    t.request_sent_us.get_or_insert_with(|| clock.now());
                }
                LlmEvent::FirstByte => t.first_byte_us = Some(clock.now()),
                LlmEvent::Started => t.mark_event(clock.now(), false),
                LlmEvent::BlockStart { index, kind } => {
                    t.mark_event(clock.now(), true);
                    blocks += 1;
                    if kinds.len() <= index {
                        kinds.resize(index + 1, String::new());
                    }
                    kinds[index].clone_from(&kind);
                    self.emit(EventKind::BlockStarted { kind });
                }
                LlmEvent::TextDelta(text) => {
                    t.mark_event(clock.now(), true);
                    self.emit(EventKind::TextDelta { text });
                }
                LlmEvent::ThinkingDelta(text) => {
                    t.mark_event(clock.now(), true);
                    self.emit(EventKind::ThinkingDelta { text });
                }
                LlmEvent::BlockStop { index, block, .. } => {
                    if block["type"] == "tool_use"
                        && let Some(id) = block["id"].as_str()
                    {
                        block_stops.insert(id.to_owned(), clock.now());
                    }
                    let kind = kinds.get(index).cloned().unwrap_or_default();
                    self.emit(EventKind::BlockFinished { kind });
                }
                LlmEvent::Retry {
                    attempt,
                    wait,
                    reason,
                } => {
                    if let Some(msg) = self.guard.retried(&self.budget) {
                        drop(stream);
                        return Reply::Budget(msg);
                    }
                    // The failed attempt's output is void: its marks go with it.
                    t.void_attempt();
                    blocks = 0;
                    kinds.clear();
                    block_stops.clear();
                    self.emit(EventKind::Retry {
                        attempt,
                        wait,
                        reason,
                    });
                }
                LlmEvent::Done(resp) => {
                    t.message_stop_us = Some(clock.now());
                    return Reply::Message(resp);
                }
            }
        }
    }

    /// Error results for calls that are answered without being run.
    fn not_run(&self, calls: &[Call], code: &str, message: &str) -> Vec<Arc<ToolOutcome>> {
        calls
            .iter()
            .map(|(id, name, input)| {
                let o = Arc::new(ToolOutcome::harness_error(
                    id,
                    name,
                    input.clone(),
                    code,
                    message,
                ));
                self.emit(EventKind::ToolCallFinished {
                    outcome: o.clone(),
                    timing: None,
                });
                o
            })
            .collect()
    }

    /// All results of one assistant turn go back in a single user message, in call order.
    fn push_results(&mut self, results: &[Arc<ToolOutcome>]) {
        let blocks: Vec<Value> = results.iter().map(|o| o.result_block()).collect();
        let at = self.history.len();
        self.history
            .push(json!({"role": "user", "content": blocks}));
        self.appended(at);
        if results.iter().any(|r| r.image.is_some()) {
            self.bound_images();
        }
    }

    /// Keep at most [`media::MAX_IMAGES_IN_HISTORY`] image blocks in history: past that, the
    /// oldest are replaced by `[image elided: …]` placeholders, down to
    /// [`media::KEEP_IMAGES_AFTER_ELISION`]. This keeps every request under the API's
    /// 20-image threshold (above which each image must be ≤ 2000 px per side) and stops
    /// screenshots from being re-sent (and re-billed) on every request.
    ///
    /// Trade-off: eliding edits an earlier message, which invalidates the prompt cache from
    /// that message on and (with preserved thinking) every later thinking block, which
    /// [`strip_thinking_from`] removes. Eliding one image per new image would pay that on
    /// every request; eliding in a batch (8 → 4) pays it once per 5 new images, and the
    /// requests in between hit the cache as usual.
    fn bound_images(&mut self) {
        if count_images(self.history.as_slice()) <= media::MAX_IMAGES_IN_HISTORY {
            return;
        }
        let edited = self.history.edit(|m| {
            let first = replace_images(
                m,
                0,
                media::KEEP_IMAGES_AFTER_ELISION,
                "elided to save context; download it again to look at it",
            )?;
            strip_thinking_from(m, first);
            Some(first)
        });
        if let Some(first) = edited {
            self.appended(first);
            self.notice(Notice::ImagesElided);
        }
    }

    /// After the API rejected a request over an image: replace the images added this turn
    /// (or, if there are none, every image) with a note. `true` if anything changed.
    fn drop_rejected_images(&mut self, turn_start: usize, e: &LlmError) -> bool {
        let why = format!(
            "removed: the API rejected it ({})",
            short(&e.to_string(), 160)
        );
        let edited = self.history.edit(|m| {
            let first =
                replace_images(m, turn_start, 0, &why).or_else(|| replace_images(m, 0, 0, &why))?;
            strip_thinking_from(m, first);
            Some(first)
        });
        let Some(first) = edited else {
            return false;
        };
        self.appended(first);
        self.notice(Notice::ImageRejected);
        true
    }

    /// Undo a turn the API rejected, so the next turn starts from a history that worked.
    /// After an image rejection, the images left in history go too.
    fn rollback(&mut self, turn_start: usize, image: bool) {
        self.history.truncate(turn_start);
        let at = self.history.len();
        // An empty group: the history was cut here (the provider drops its last count).
        self.appended(at);
        if image {
            let edited = self.history.edit(|m| {
                let first = replace_images(m, 0, 0, "removed after the API rejected a request")?;
                strip_thinking_from(m, first);
                Some(first)
            });
            if let Some(first) = edited {
                self.appended(first);
            }
        }
        self.notice(Notice::RolledBack);
    }

    /// Run every call of one response concurrently; results in call order. Also returns,
    /// when the turn was cancelled, the calls that were in flight then and the ids of those
    /// that had not returned [`EngineConfig::cancel_wait`] later; and the reason when the
    /// sandbox never came up.
    ///
    /// On cancel every running call sees its token fire. A call that returns within the
    /// wait is recorded with what it returned (a stopped `bash` returns its partial
    /// output); one that does not is dropped and answered with a note.
    ///
    /// Calls of caller tools ([`EngineConfig::caller_tools`]) wait for their answer in the
    /// same set; they stop at once on a cancel. A round of only those, or of tools that do
    /// not run in the sandbox ([`ToolExecutor::needs_sandbox`]), does not wait for (or
    /// start) the sandbox.
    #[allow(clippy::type_complexity)]
    async fn run_tools(
        &mut self,
        calls: &[Call],
        invalid: &HashMap<String, String>,
        stop: &TurnStop,
        clock: &Clock,
        t: &mut StepTimings,
        block_stops: &HashMap<String, u64>,
    ) -> (
        Vec<Arc<ToolOutcome>>,
        Option<(Vec<(String, String)>, Vec<String>)>,
        Option<String>,
    ) {
        let mut slots: Vec<Option<Arc<ToolOutcome>>> = vec![None; calls.len()];
        let mut marks: Vec<Option<ToolTiming>> = vec![None; calls.len()];
        let mut interrupted = false;

        // The first tool call of a session is what waits for the sandbox, not the model
        // request before it (and, lazy, what starts it). Once the sandbox is up this returns
        // at once.
        let mut resolved = calls.to_vec();
        let mut local = HashMap::new();
        if let Some(catalog) = &self.deferred {
            for (id, name, input) in &mut resolved {
                if invalid.contains_key(id) {
                    continue;
                }
                match name.as_str() {
                    "tool_search" => {
                        local.insert(id.clone(), catalog.search(input));
                    }
                    "tool_call" => match catalog.prepare_call(input) {
                        Ok((inner, args)) => {
                            *name = inner;
                            *input = args;
                        }
                        Err(error) => {
                            local.insert(id.clone(), error);
                        }
                    },
                    _ => {}
                }
            }
        }
        let calls = resolved.as_slice();
        let sandbox = calls.iter().any(|(id, name, _)| {
            !invalid.contains_key(id)
                && !local.contains_key(id)
                && !self.caller_tools.contains(name)
                && self.exec.needs_sandbox(name)
        });
        let lazy = sandbox && self.exec.is_lazy();
        if lazy {
            self.sandbox.asked = true;
        }
        let waited = Instant::now();
        let ready = tokio::select! {
            biased;
            () = stop.cancel.cancelled() => None,
            r = self.exec.ready(), if sandbox => Some(r.map(Some)),
            () = std::future::ready(()), if !sandbox => Some(Ok(None)),
        };
        t.sandbox_wait_us = super::timing::us(waited.elapsed());
        // A lazy start is the turn's to report (an eager one is reported at startup).
        let ready = ready.map(|r| match r {
            Ok(Some(info))
                if lazy && self.sandbox.reported.as_deref() != Some(info.id.as_str()) =>
            {
                self.sandbox.reported = Some(info.id.clone());
                self.emit(EventKind::SandboxReady { info });
                None
            }
            Ok(_) => None,
            Err(message) => {
                if lazy {
                    self.emit(EventKind::SandboxFailed {
                        message: message.clone(),
                    });
                }
                Some(message)
            }
        });
        let lost = ready.unwrap_or_else(|| {
            interrupted = true;
            None
        });

        // What one result of this round may take of the room the conversation has left.
        let c = self.context_usage();
        let cap = self.context.result_cap(c.window, c.used, calls.len());
        let mut set = JoinSet::new();
        if !interrupted && lost.is_none() {
            for (i, (id, name, input)) in calls.iter().enumerate() {
                if let Some(raw) = invalid.get(id) {
                    let o = Arc::new(ToolOutcome::harness_error(
                        id,
                        name,
                        input.clone(),
                        "INVALID_JSON",
                        &format!(
                            "tool input was not a valid JSON object, so the tool was not run: {raw}"
                        ),
                    ));
                    self.finish_tool(&o, None);
                    slots[i] = Some(o);
                    continue;
                }
                if let Some(mut output) = local.remove(id) {
                    self.emit(EventKind::ToolCallStarted {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    });
                    cap_result(name, &mut output, cap);
                    let outcome = Arc::new(ToolOutcome::from_dispatch(
                        id,
                        name,
                        input.clone(),
                        Ok(output),
                        Duration::ZERO,
                    ));
                    self.finish_tool(&outcome, None);
                    slots[i] = Some(outcome);
                    continue;
                }
                if self.caller_tools.contains(name) {
                    slots[i] = self.wait_for_caller(&mut set, i, (id, name, input), stop, cap);
                    continue;
                }
                self.emit(EventKind::ToolCallStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                });
                let exec = self.exec.clone();
                let token = stop.cancel.clone();
                let (id, name, input) = (id.clone(), name.clone(), input.clone());
                set.spawn(async move {
                    let start = Instant::now();
                    let call = ToolCallRef {
                        id: &id,
                        name: &name,
                    };
                    let reply = exec.dispatch_call(call, input.clone(), token.clone()).await;
                    let mut o =
                        ToolOutcome::from_dispatch(&id, &name, input, reply, start.elapsed());
                    attach_media(&*exec, &mut o, &token).await;
                    // Whatever the tool is (the sandbox's, a host's MCP server), its
                    // result cannot fill the window: the middle is cut out and says so.
                    cap_result(&name, &mut o.output, cap);
                    let end = Instant::now();
                    o.elapsed = end.duration_since(start);
                    (i, o, start, end)
                });
            }
        }

        // Set at the cancel: which calls were in flight, and when to stop waiting for them.
        let mut in_flight: Option<Vec<bool>> = interrupted.then(|| vec![true; calls.len()]);
        let mut deadline = None;
        let dispatched = !set.is_empty();
        loop {
            tokio::select! {
                next = set.join_next() => match next {
                    None => break,
                    Some(Ok((i, o, start, end))) => {
                        let timing = ToolTiming {
                            id: o.id.clone(),
                            name: o.name.clone(),
                            block_stop_us: block_stops.get(&o.id).copied(),
                            start_us: clock.at(start),
                            end_us: clock.at(end),
                        };
                        let o = Arc::new(o);
                        self.finish_tool(&o, Some(timing.clone()));
                        marks[i] = Some(timing);
                        slots[i] = Some(o);
                    }
                    Some(Err(e)) if e.is_cancelled() => {}
                    Some(Err(e)) => tracing::warn!("tool task failed: {e}"),
                },
                () = stop.cancel.cancelled(), if !interrupted => {
                    interrupted = true;
                    in_flight = Some(slots.iter().map(Option::is_none).collect());
                    deadline = Some(tokio::time::Instant::now() + self.cancel_wait);
                }
                // Not confirmed in time, or nobody waits any more: dropping a call closes
                // what it holds in the sandbox.
                () = give_up(deadline, &stop.force), if deadline.is_some() => {
                    deadline = None;
                    set.abort_all();
                }
            }
        }
        t.tools = marks.into_iter().flatten().collect();

        let running: Vec<(String, String)> = in_flight
            .iter()
            .flatten()
            .zip(calls)
            .filter(|(running, _)| **running)
            .map(|(_, (id, name, _))| (id.clone(), name.clone()))
            .collect();
        let mut unconfirmed = Vec::new();
        let results = slots
            .into_iter()
            .zip(calls)
            .map(|(slot, (id, name, input))| {
                slot.unwrap_or_else(|| {
                    // A caller call stopped by force after its answer was taken: the
                    // caller was told so, so the answer is the result.
                    if let Some(a) = self.pending.take_left(id) {
                        let mut o = ToolOutcome::from_caller(
                            id,
                            name,
                            input.clone(),
                            a.output,
                            a.is_error,
                            Duration::ZERO,
                        );
                        cap_result(name, &mut o.output, cap);
                        let o = Arc::new(o);
                        self.finish_tool(&o, None);
                        return o;
                    }
                    let (code, msg) = if let Some(m) = &lost {
                        ("sandbox_unavailable", m.as_str())
                    } else if interrupted && dispatched {
                        unconfirmed.push(id.clone());
                        ("interrupted", ABANDONED)
                    } else if interrupted {
                        ("interrupted", NOT_STARTED)
                    } else {
                        ("internal_error", "the tool call crashed in the harness")
                    };
                    let o = Arc::new(ToolOutcome::harness_error(
                        id,
                        name,
                        input.clone(),
                        code,
                        msg,
                    ));
                    self.emit(EventKind::ToolCallFinished {
                        outcome: o.clone(),
                        timing: None,
                    });
                    o
                })
            })
            .collect();
        (results, interrupted.then_some((running, unconfirmed)), lost)
    }

    /// Announce call `i` of a caller tool and wait in `set` for its answer
    /// ([`super::caller`]). The call is waiting before it is announced, so an answer to the
    /// announcement finds it. `Some`: the call's result at once, it does not wait.
    fn wait_for_caller(
        &mut self,
        set: &mut JoinSet<(usize, ToolOutcome, Instant, Instant)>,
        i: usize,
        (id, name, input): (&String, &String, &Value),
        stop: &TurnStop,
        cap: usize,
    ) -> Option<Arc<ToolOutcome>> {
        let Some(waiting) = self.pending.wait(id) else {
            // Two calls of the round with one id: an answer could not tell them apart.
            let o = Arc::new(ToolOutcome::harness_error(
                id,
                name,
                input.clone(),
                "duplicate_call_id",
                "another call of this response has the same id, so this one was not run",
            ));
            self.finish_tool(&o, None);
            return Some(o);
        };
        self.emit(EventKind::ToolCallWaiting {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        let (token, timeout) = (stop.cancel.clone(), self.caller_tool_timeout);
        let (id, name, input) = (id.clone(), name.clone(), input.clone());
        set.spawn(async move {
            let start = Instant::now();
            let mut o = answer_of(waiting, token, timeout, (&id, &name, input)).await;
            // The caller's answer cannot fill the window either.
            cap_result(&name, &mut o.output, cap);
            (i, o, start, Instant::now())
        });
        None
    }

    fn finish_tool(&mut self, o: &Arc<ToolOutcome>, timing: Option<ToolTiming>) {
        self.emit(EventKind::ToolCallFinished {
            outcome: o.clone(),
            timing,
        });
    }
}

/// The default engine: the native turn loop of a [`Session`].
///
/// Uses the same supervised step as any external engine.
pub(crate) struct NativeAgentEngine;

impl AgentEngine for NativeAgentEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            caller_tools: true,
            context: true,
            steering: true,
        }
    }

    fn uses_session_services(&self) -> bool {
        true
    }

    fn run_turn<'a>(&'a self, cx: &'a mut TurnCx<'_>) -> BoxFuture<'a, TurnResult> {
        Box::pin(async move {
            loop {
                if let Some(result) = cx.step().await {
                    return result;
                }
            }
        })
    }
}

/// What an engine panic carried, for the turn's error.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    }
}

fn fatal_message(results: &[Arc<ToolOutcome>]) -> Option<String> {
    results.iter().find(|o| o.fatal).map(|f| {
        f.output["error"]["message"]
            .as_str()
            .unwrap_or("sandbox lost")
            .to_owned()
    })
}

fn usage_since(now: &Usage, before: &Usage) -> Usage {
    Usage {
        input_tokens: now.input_tokens.saturating_sub(before.input_tokens),
        output_tokens: now.output_tokens.saturating_sub(before.output_tokens),
        cache_creation_input_tokens: now
            .cache_creation_input_tokens
            .saturating_sub(before.cache_creation_input_tokens),
        cache_read_input_tokens: now
            .cache_read_input_tokens
            .saturating_sub(before.cache_read_input_tokens),
        cost_nanousd: now
            .cost_nanousd
            .map(|n| n.saturating_sub(before.cost_nanousd.unwrap_or(0))),
    }
}

/// Images reach the model as `image` blocks, never as base64 text: a `download` is
/// reshaped; a binary `file_read` of an image path fetches the bytes with `download`.
async fn attach_media(exec: &dyn ToolExecutor, o: &mut ToolOutcome, cancel: &CancelToken) {
    if o.is_error {
        return;
    }
    match o.name.as_str() {
        "download" => o.shape_download(),
        "file_read" => {
            let Some(path) = media::file_read_image_path(&o.input, &o.output) else {
                return;
            };
            if cancel.is_cancelled() {
                return;
            }
            let params = json!({"path": path, "max_bytes": media::MAX_IMAGE_BYTES});
            let dl = match exec.dispatch("download", params, cancel.clone()).await {
                Ok(v) => v,
                Err(e) => e.to_json(),
            };
            let (out, img) = media::attach_to_file_read(&o.output, &dl);
            o.output = out;
            o.image = img;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc as Shared, Mutex as SharedMutex};

    use super::super::exec::fake::FakeExecutor;
    use super::super::history::tests::{assistant_with_thinking, image_result};
    use super::*;
    use crate::engine::CancelSource;
    use crate::engine::CompactMethod;
    use crate::engine::SessionStorage;
    use crate::engine::context::{DEFAULT_MAX_RESULT_BYTES, estimate_tokens};
    use crate::llm::fake::{ScriptedLlm, reply, text, tool_use};
    use crate::ports::context::CompactionResult;
    use crate::ports::store::{MemorySessionStore, SessionStore};
    use crate::store::{SessionHeader, SessionSpec};

    #[tokio::test]
    async fn bounded_images_edit_history_in_batches() {
        let out = Arc::new(Emitter::unsaved("s"));
        let cfg = EngineConfig::new(
            Arc::new(ScriptedLlm::new(Vec::new())),
            Arc::new(FakeExecutor::new()),
            "sys",
            Vec::new(),
        );
        let mut s = Session::new(cfg, out, Arc::default());
        let mut edits = 0;
        for i in 0..20 {
            s.history.push(assistant_with_thinking(&format!("t{i}")));
            let before = s.messages().to_vec();
            s.history.push(image_result(&format!("t{i}"), "s.png"));
            s.bound_images();
            assert!(count_images(s.messages()) <= media::MAX_IMAGES_IN_HISTORY);
            if s.messages()[..before.len()] != before[..] {
                edits += 1;
            }
        }
        // 20 images: elide at the 9th, 14th and 19th → 3 cache-breaking edits, not 12.
        assert_eq!(edits, 3);
        assert_eq!(count_images(s.messages()), 5);
    }

    /// What the session told the test provider, kept after the provider moved into it.
    #[derive(Clone, Default)]
    struct Seen(Shared<SharedMutex<Vec<String>>>);

    impl Seen {
        fn push(&self, what: impl Into<String>) {
            self.0.lock().expect("seen").push(what.into());
        }

        fn of(&self) -> Vec<String> {
            self.0.lock().expect("seen").clone()
        }
    }

    /// A provider that adds one message to the end of every ordinary request, and records
    /// what the session tells it.
    struct ViewProvider {
        seen: Seen,
    }

    impl ContextProvider for ViewProvider {
        fn on_append(&mut self, group: AppendedGroup<'_>) {
            self.seen.push(format!(
                "append@{}..{}",
                group.position,
                group.position + group.messages.len()
            ));
        }

        fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared {
            if req.reason != PrepareReason::Request {
                return Prepared::AsIs;
            }
            let mut view = req.history.to_vec();
            view.push(json!({"role": "user", "content": "[view]"}));
            Prepared::View(view)
        }

        fn on_usage(&mut self, _model: &str, _usage: &Usage, _covers: Option<usize>) {}

        fn on_commit(&mut self, revision: u64) {
            self.seen.push(format!("commit@{revision}"));
        }

        fn estimate(&self, history: &[Value]) -> u64 {
            history.iter().map(estimate_tokens).sum()
        }

        fn reset(&mut self) {
            self.seen.push("reset");
        }

        fn close(&mut self) {
            self.seen.push("close");
        }

        fn usage(&self, history: &[Value], _model: &str, _stated: Option<u64>) -> ContextUsage {
            ContextUsage {
                used: self.estimate(history),
                window: 128_000,
            }
        }

        fn result_cap(&self, _window: u64, _used: u64, _calls: usize) -> usize {
            DEFAULT_MAX_RESULT_BYTES
        }
    }

    /// A view changes the next actual model request only: the canonical history, the
    /// journal and the tool calls stay as they were.
    #[tokio::test]
    async fn a_provider_view_changes_the_request_not_the_history_the_journal_or_tools() {
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(
                vec![tool_use("t1", "bash", json!({"command": "echo hi"}))],
                "tool_use",
            ),
            reply(vec![text("done")], "end_turn"),
        ]));
        let exec = Arc::new(FakeExecutor::new());
        let store = Arc::new(MemorySessionStore::new());
        let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
        cfg.session_id = "view".into();
        cfg.store = Some(
            SessionStorage::create(
                store.clone(),
                SessionHeader::new("view", "fake-model", "sys", SessionSpec::default()),
            )
            .unwrap(),
        );
        let out = Arc::new(Emitter::unsaved("view"));
        let mut s = Session::new(cfg, out, Arc::default());
        let seen = Seen::default();
        s.context = Box::new(ViewProvider { seen: seen.clone() });
        let (cancel, force) = (CancelSource::new(), CancelSource::new());
        let stop = TurnStop {
            cancel: cancel.token(),
            force: force.token(),
        };
        s.run_turn(Some("hello".into()), &stop).await;

        // Both requests carried the view...
        let requests = llm.requests();
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert_eq!(req.last().unwrap()["content"], "[view]");
        }
        // ...and the canonical history did not, nor did the journal.
        let history = s.messages().to_vec();
        assert!(
            history.iter().all(|m| m["content"] != "[view]"),
            "{history:?}"
        );
        assert_eq!(
            history.iter().filter(|m| m["content"] == "hello").count(),
            1
        );
        let saved = store.load("view").unwrap();
        assert_eq!(saved.messages, history);
        // The tool ran once, as it always would: the view is not execution.
        assert_eq!(exec.calls().len(), 1);
        assert_eq!(exec.calls()[0].0, "bash");

        // Every completed group was reported at its position, and nothing was committed
        // (nothing was compacted).
        let recorded = seen.of();
        for group in ["append@0..1", "append@1..2", "append@2..3", "append@3..4"] {
            assert!(
                recorded.contains(&group.to_string()),
                "{group}: {recorded:?}"
            );
        }
        assert!(
            !recorded.iter().any(|e| e.starts_with("commit@")),
            "{recorded:?}"
        );
    }

    /// Reset and close reach the provider.
    #[tokio::test]
    async fn reset_and_close_reach_the_context_provider() {
        let cfg = EngineConfig::new(
            Arc::new(ScriptedLlm::new(Vec::new())),
            Arc::new(FakeExecutor::new()),
            "sys",
            Vec::new(),
        );
        let out = Arc::new(Emitter::unsaved("s"));
        let mut s = Session::new(cfg, out, Arc::default());
        let seen = Seen::default();
        s.context = Box::new(ViewProvider { seen: seen.clone() });
        s.reset();
        assert!(seen.of().contains(&"reset".to_string()));
        s.end();
        assert!(seen.of().contains(&"close".to_string()));
    }

    /// A provider that plans its own compaction and commits its own replacement.
    struct CompactProvider;

    impl ContextProvider for CompactProvider {
        fn on_append(&mut self, _group: AppendedGroup<'_>) {}

        fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared {
            match req.reason {
                PrepareReason::Compact(reason) => Prepared::Compact { reason },
                PrepareReason::Request => Prepared::AsIs,
            }
        }

        fn plan_compaction(&mut self, req: CompactionRequest<'_>) -> CompactionPlan {
            CompactionPlan::ready(
                req.reason,
                req.revision,
                0,
                CompactMethod::Dropped,
                vec![json!({"role": "user", "content": "[planned]"})],
            )
        }

        fn finish_compaction(
            &mut self,
            _plan: CompactionPlan,
            _summary: Option<&str>,
        ) -> CompactionResult {
            CompactionResult::done(
                vec![json!({"role": "user", "content": "[custom]"})],
                CompactMethod::Dropped,
                0,
            )
        }

        fn on_usage(&mut self, _model: &str, _usage: &Usage, _covers: Option<usize>) {}

        fn on_commit(&mut self, _revision: u64) {}

        fn estimate(&self, history: &[Value]) -> u64 {
            history.iter().map(estimate_tokens).sum()
        }

        fn reset(&mut self) {}

        fn close(&mut self) {}

        fn usage(&self, history: &[Value], _model: &str, _stated: Option<u64>) -> ContextUsage {
            ContextUsage {
                used: self.estimate(history),
                window: 128_000,
            }
        }

        fn result_cap(&self, _window: u64, _used: u64, _calls: usize) -> usize {
            DEFAULT_MAX_RESULT_BYTES
        }
    }

    /// A provider's own replacement still goes through the session: journaled as a
    /// compaction and emitted with the session's numbers.
    #[tokio::test]
    async fn a_provider_compaction_is_journaled_and_emitted_by_the_session() {
        let store = Arc::new(MemorySessionStore::new());
        let mut cfg = EngineConfig::new(
            Arc::new(ScriptedLlm::new(Vec::new())),
            Arc::new(FakeExecutor::new()),
            "sys",
            Vec::new(),
        );
        cfg.session_id = "custom".into();
        cfg.store = Some(
            SessionStorage::create(
                store.clone(),
                SessionHeader::new("custom", "fake-model", "sys", SessionSpec::default()),
            )
            .unwrap(),
        );
        let out = Arc::new(Emitter::unsaved("custom"));
        let mut events = out.events();
        let mut s = Session::new(cfg, out, Arc::default());
        s.context = Box::new(CompactProvider);
        s.history.push(json!({"role": "user", "content": "hello"}));
        let (cancel, force) = (CancelSource::new(), CancelSource::new());
        let stop = TurnStop {
            cancel: cancel.token(),
            force: force.token(),
        };
        s.run_compact(&stop).await;

        // The provider's replacement is the history now, in memory and in the journal.
        let replacement = vec![json!({"role": "user", "content": "[custom]"})];
        assert_eq!(s.messages(), replacement.as_slice());
        assert_eq!(store.load("custom").unwrap().messages, replacement);

        // And the event says so, with the session's numbers.
        let mut compacted = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let EventKind::Compacted {
                reason,
                method,
                messages_before,
                messages_after,
                ..
            } = ev.kind
            {
                compacted.push((reason, method, messages_before, messages_after));
            }
        }
        assert_eq!(
            compacted,
            [(CompactReason::Manual, CompactMethod::Dropped, 1, 1)]
        );
    }

    /// A step record as the native loop builds one.
    fn step_record(step: u32) -> StepRecord<'static> {
        StepRecord {
            ts: "2026-12-18T00:00:00Z".into(),
            turn: 1,
            step,
            model: "fake-model".into(),
            base: 0,
            messages: std::borrow::Cow::Owned(vec![
                json!({"role": "user", "content": format!("step {step}")}),
            ]),
            totals: UsageTotals::default(),
            compaction: None,
            provider: None,
        }
    }

    /// Steps sent by a running turn are acknowledged by the session while the turn goes
    /// on, in order: the turn's wait for each ack is served, not deadlocked.
    #[tokio::test]
    async fn completed_steps_are_acked_while_the_turn_runs() {
        let out = Arc::new(Emitter::unsaved("s"));
        let journal = JournalService::new(None);
        let force = CancelSource::new();
        let token = force.token();
        let (steps, queue) = completed_steps();
        let seen = Shared::new(SharedMutex::new(Vec::new()));
        let mut fut = Box::pin({
            let seen = seen.clone();
            async move {
                for step in [1, 2] {
                    let ack = steps.complete(step_record(step)).await;
                    seen.lock().expect("seen").push(ack);
                }
                Ok(TurnResult::done())
            }
        });
        let end = tokio::time::timeout(
            Duration::from_secs(5),
            drive_native(&mut fut, Some(queue), &journal, &out, &token),
        )
        .await
        .expect("the turn does not wait forever");
        assert!(matches!(end, EngineEnd::Returned(_)));
        assert_eq!(
            *seen.lock().expect("seen"),
            [Ok(StepAck::Recorded), Ok(StepAck::Recorded)]
        );
    }

    /// A hard cancel (a close, a second cancel) drops the queue: a step waiting for its
    /// acknowledgement is released, and the turn finishes instead of hanging.
    #[tokio::test]
    async fn a_hard_cancel_cancels_a_pending_ack() {
        let out = Arc::new(Emitter::unsaved("s"));
        let journal = JournalService::new(None);
        let force = CancelSource::new();
        let token = force.token();
        let (steps, queue) = completed_steps();
        let seen = Shared::new(SharedMutex::new(Vec::new()));
        let mut fut = Box::pin({
            let seen = seen.clone();
            async move {
                let ack = steps.complete(step_record(1)).await;
                seen.lock().expect("seen").push(ack);
                Ok(TurnResult::done())
            }
        });
        // Cancelled hard before the turn runs: its step is never acknowledged.
        force.cancel();
        let end = tokio::time::timeout(
            Duration::from_secs(5),
            drive_native(&mut fut, Some(queue), &journal, &out, &token),
        )
        .await
        .expect("the turn does not hang");
        assert!(matches!(end, EngineEnd::Returned(_)));
        assert_eq!(*seen.lock().expect("seen"), [Err(EngineStopped)]);
    }
}
