//! The agent engine port: how one session runs a turn.
//!
//! This is the engine boundary of `docs/agent-ports.md` (port 4). The session task keeps
//! what belongs to the session: admission, the ordered event stream and its sequence
//! numbers, caller-result routing, persistence and the terminal event. An [`AgentEngine`]
//! runs one turn at a time inside it, through a [`TurnCx`] and nothing else.
//!
//! The native loop is the default. [`EngineServices`] lets an assembled session substitute
//! another engine (and another context policy) without changing the public
//! [`EngineConfig`](crate::engine::EngineConfig) or its literals.
//!
//! What a turn may do through [`TurnCx`]: read its input, the model name and the history
//! (read-only); append turn events to the session's stream ([`TurnCx::emit`]); announce a
//! caller tool call and wait for its answer ([`TurnCx::wait_caller`]); observe the turn's
//! stop token. It cannot open the journal, reach the sandbox backend, or emit an event of
//! the session's own lifecycle (the terminal one included) out of order.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::engine::caller::{PendingCallerCalls, answer_of};
use crate::engine::exec::CancelToken;
use crate::engine::timing::Clock;
use crate::engine::{
    Emitter, EngineStopped, EventKind, InFlight, Session, TurnOutcome, TurnTimings,
};
use crate::llm::{ErrorClass, Usage};
use crate::store::StepRecord;
use crate::tools::ToolOutcome;

/// What starts a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnInput {
    /// A new user message.
    Prompt(String),
    /// Run from the history as it is, which must end in a user message.
    Continue,
}

impl TurnInput {
    /// The operation's name, as refusals say it.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Prompt(_) => "prompt",
            Self::Continue => "continue",
        }
    }
}

/// What an engine supports, declared before a turn starts.
///
/// The session checks what the turn will need (caller tools, when the session has any)
/// and refuses the turn with an [`EventKind::Error`] before it has any effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineCapabilities {
    /// It announces calls of the caller's own tools and waits for their answers
    /// ([`TurnCx::wait_caller`]).
    pub caller_tools: bool,
    /// It uses the session's context policy (sizing, compaction) during a turn.
    pub context: bool,
    /// It takes messages while a turn is running ([`Op::Steer`](crate::engine::Op::Steer)):
    /// [`TurnCx::step`] puts them in the history and asks for one more step. Without it the
    /// session refuses them.
    pub steering: bool,
}

impl EngineCapabilities {
    /// Nothing beyond running a turn on the history.
    pub const NONE: Self = Self {
        caller_tools: false,
        context: false,
        steering: false,
    };
    /// Everything the trait can express.
    pub const ALL: Self = Self {
        caller_tools: true,
        context: true,
        steering: true,
    };
}

/// How a turn ended, with what it spent.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    /// The same outcomes the native loop reports ([`TurnOutcome`]).
    pub outcome: TurnOutcome,
    /// Token usage of the turn, for the session to add to its totals. The native engine
    /// accounts its usage into the session as it runs and leaves this empty.
    pub usage: Usage,
    /// Set when the turn was cancelled while something was in flight.
    pub in_flight: Option<InFlight>,
    /// What kind of model failure ended the turn, when one did.
    pub failure: Option<ErrorClass>,
    /// The turn's timing marks, when the engine took them. `None`: the session times the
    /// turn around the engine.
    pub timings: Option<TurnTimings>,
}

impl TurnResult {
    /// A turn that ended with `outcome`, having spent nothing.
    #[must_use]
    pub fn new(outcome: TurnOutcome) -> Self {
        Self {
            outcome,
            usage: Usage::default(),
            in_flight: None,
            failure: None,
            timings: None,
        }
    }

    /// A turn that finished normally.
    #[must_use]
    pub fn done() -> Self {
        Self::new(TurnOutcome::Done)
    }

    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    #[must_use]
    pub fn with_in_flight(mut self, in_flight: Option<InFlight>) -> Self {
        self.in_flight = in_flight;
        self
    }

    #[must_use]
    pub fn with_failure(mut self, failure: Option<ErrorClass>) -> Self {
        self.failure = failure;
        self
    }

    #[must_use]
    pub fn with_timings(mut self, timings: TurnTimings) -> Self {
        self.timings = Some(timings);
        self
    }
}

/// The engine of a session: it runs one turn at a time.
///
/// It is chosen when the session opens and never switched mid-turn. The session task
/// supervises it: the event sequence, the journal before the terminal event,
/// cancellation, caller-result routing and shutdown stay the session's, and every started
/// turn ends with exactly one [`EventKind::TurnFinished`] (also when the engine panics, or
/// is dropped after a cancel).
pub trait AgentEngine: Send + Sync {
    /// What this engine supports.
    fn capabilities(&self) -> EngineCapabilities;

    /// Opt into the session's supervised model and tool steps. Engines that
    /// produce their own events without using these services leave this disabled.
    fn uses_session_services(&self) -> bool {
        false
    }

    /// Run one turn. `cx` is the engine's only way into the session: read its input,
    /// model and history; emit turn events; wait for caller tool answers; watch the stop
    /// token.
    ///
    /// Cancellation is cooperative: when the stop token fires, return promptly with
    /// [`TurnOutcome::Interrupted`] (or whatever the stop produced). After a cancel the
    /// session may drop this future at any await point, so it must not leave anything
    /// inconsistent behind.
    fn run_turn<'a>(&'a self, cx: &'a mut TurnCx<'_>) -> BoxFuture<'a, TurnResult>;
}

/// What a session is assembled with. `None` fields are the native defaults.
#[derive(Default)]
pub struct EngineServices {
    /// The engine of the session. `None`: the native turn loop.
    pub engine: Option<Arc<dyn AgentEngine>>,
    /// The context policy of the session. `None`:
    /// [`NativeContextProvider`](crate::ports::context::NativeContextProvider).
    pub context: Option<Box<dyn crate::ports::context::ContextProvider>>,
}

/// One turn as an engine sees it: the validated path into the session.
///
/// It holds the turn input, the stop token, the emitter (which appends to the session's
/// one ordered event stream), the shared pending caller calls, the model name and a
/// read-only view of the history. It holds no store and no executor: a substituted engine
/// cannot reach the session's journal or its sandbox. Engines opt into supervised model and tool
/// execution through [`AgentEngine::uses_session_services`] and [`Self::step`].
pub struct TurnCx<'a> {
    input: TurnInput,
    out: Arc<Emitter>,
    pending: Arc<PendingCallerCalls>,
    caller_tools: std::collections::HashSet<String>,
    model: String,
    /// The history as the turn found it. Empty for the native engine, which holds the
    /// session itself (see [`NativeTurn`]).
    history: &'a [Value],
    // Keep TurnCx Sync even though the session is only Send. Access through
    // &mut self needs no lock across an await.
    native: std::sync::Mutex<Option<NativeTurn<'a>>>,
    cancel: CancelToken,
    force: CancelToken,
    caller_tool_timeout: Duration,
}

/// What the native engine sees through its [`TurnCx`]: the session's turn state, the
/// turn's clock, and the completed-step channel the session services while the turn runs.
/// Crate-private: only the supervised step uses it. The public port never
/// names it.
pub(crate) struct NativeTurn<'a> {
    pub(crate) session: &'a mut Session,
    pub(crate) clock: Clock,
    pub(crate) timings: TurnTimings,
    /// The completed-step channel the session services while this turn runs.
    pub(crate) steps: CompletedSteps,
}

impl<'a> TurnCx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        input: TurnInput,
        out: Arc<Emitter>,
        pending: Arc<PendingCallerCalls>,
        caller_tools: std::collections::HashSet<String>,
        model: String,
        history: &'a [Value],
        native: Option<NativeTurn<'a>>,
        cancel: CancelToken,
        force: CancelToken,
        caller_tool_timeout: Duration,
    ) -> Self {
        Self {
            input,
            out,
            pending,
            caller_tools,
            model,
            history,
            native: std::sync::Mutex::new(native),
            cancel,
            force,
            caller_tool_timeout,
        }
    }

    /// What this turn runs.
    #[must_use]
    pub fn input(&self) -> &TurnInput {
        &self.input
    }

    /// The model the session is configured with.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The canonical history, as this turn found it. Read-only: only the session writes it.
    /// (The native engine holds the session itself and reads it there.)
    #[must_use]
    pub fn history(&self) -> &[Value] {
        self.history
    }

    /// Inspect canonical messages between supervised steps, including the
    /// model response and any tool results. The borrow ends before another
    /// step can start. Outside an active supervised turn, use [`Self::history`].
    pub fn step_history(&mut self) -> Option<&[Value]> {
        self.native
            .get_mut()
            .expect("turn state")
            .as_ref()
            .map(|turn| turn.session.messages())
    }

    /// Run one supervised model request and its tool round. This includes
    /// context preparation, budget and approval checks, cancellation, usage
    /// accounting and acknowledgement of any intermediate journal step.
    /// Return the terminal result unchanged when present. Otherwise decide
    /// whether to request another step. The session enforces its step limit.
    /// An engine must opt in via [`AgentEngine::uses_session_services`].
    pub async fn step(&mut self) -> Option<TurnResult> {
        let slot = self.native.get_mut().expect("turn state");
        let Some(state) = slot.as_mut() else {
            return Some(TurnResult::new(TurnOutcome::Failed(
                "session steps unavailable or already finished".into(),
            )));
        };
        let result = state
            .session
            .run_supervised_step(
                &self.input,
                self.cancel.clone(),
                self.force.clone(),
                &state.clock,
                &state.steps,
                &mut state.timings,
            )
            .await;
        if result.is_some() {
            *slot = None;
        }
        result
    }

    /// The turn's stop token: it resolves, once, when the turn is cancelled.
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves when the turn is cancelled.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Append one event of the turn to the session's ordered stream.
    ///
    /// Events of the session's own lifecycle ([`EventKind::Ready`], the sandbox ones,
    /// [`EventKind::TurnStarted`], [`EventKind::TurnFinished`], [`EventKind::HistoryReset`],
    /// [`EventKind::Closed`]) are ignored: the session emits those, exactly once each.
    pub fn emit(&self, kind: EventKind) {
        if is_turn_event(&kind) {
            self.out.emit(kind);
        } else {
            tracing::warn!("the session's engine tried to emit a session-owned event");
        }
    }

    /// Announce a call of a caller tool, wait for its answer (or the session's timeout,
    /// or the cancel), and report the result: [`EventKind::ToolCallWaiting`], then
    /// [`EventKind::ToolCallFinished`]. The outcome is the answer, or the reason there is
    /// none.
    pub async fn wait_caller(&self, id: &str, name: &str, input: Value) -> Arc<ToolOutcome> {
        if !self.caller_tools.contains(name) {
            return Arc::new(ToolOutcome::harness_error(
                id,
                name,
                input,
                "unknown_tool",
                "the caller did not register this tool",
            ));
        }
        let Some(waiting) = self.pending.wait(id) else {
            // Two calls with one id: an answer could not tell them apart.
            let outcome = Arc::new(ToolOutcome::harness_error(
                id,
                name,
                input,
                "duplicate_call_id",
                "another call of this response has the same id, so this one was not run",
            ));
            self.emit(EventKind::ToolCallFinished {
                outcome: outcome.clone(),
                timing: None,
            });
            return outcome;
        };
        self.out.emit(EventKind::ToolCallWaiting {
            id: id.to_owned(),
            name: name.to_owned(),
            input: input.clone(),
        });
        let outcome = Arc::new(
            answer_of(
                waiting,
                self.cancel.clone(),
                self.caller_tool_timeout,
                (id, name, input),
            )
            .await,
        );
        self.emit(EventKind::ToolCallFinished {
            outcome: outcome.clone(),
            timing: None,
        });
        outcome
    }
}

/// The events an engine may emit: what happens inside a turn. The session owns the rest
/// (the start of the turn, its one end, the sandbox and the closing of the stream).
fn is_turn_event(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::BlockStarted { .. }
            | EventKind::TextDelta { .. }
            | EventKind::ThinkingDelta { .. }
            | EventKind::BlockFinished { .. }
            | EventKind::Retry { .. }
            | EventKind::Usage { .. }
            | EventKind::Compacted { .. }
            | EventKind::ToolCallStarted { .. }
            | EventKind::ToolCallFinished { .. }
            | EventKind::Notice(_)
            | EventKind::Error { .. }
    )
}

/// The most completed steps that wait for the session task at once.
///
/// An engine that follows the contract has one in flight (it waits for the ack), so this
/// only bounds a burst: an engine that sends without waiting cannot make the session
/// buffer unbounded work. Small on purpose: a step is a whole record, and backpressure is
/// the point.
pub const COMPLETED_STEPS_CAPACITY: usize = 8;

/// What the session task did with one completed step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAck {
    /// It is in the journal (or the session is not saved).
    Recorded,
    /// The journal could not be written: the step is not saved, and the turn goes on.
    NotSaved,
}

/// One completed step of a turn, on its way from an engine to the session task.
///
/// A step is complete when its assistant message and its tool results are in the turn's
/// history. The session task is the one journal writer: it takes the step, records it and
/// acknowledges it ([`StepAck`]). An engine waits for the acknowledgement before its next
/// model request, so the journal never falls behind the conversation.
///
/// The record is built by the engine, with the messages it carries owned: the session task
/// can write it while the engine keeps the turn's history to itself. The native loop sends
/// one at every step boundary (`Session::complete_step` in `engine/turn.rs`); the session
/// task services the queue while the turn runs. When the turn is cancelled hard the queue
/// is dropped: pending acknowledgements fail, and the turn goes on without them (its turn
/// record writes what is left).
#[derive(Debug)]
pub struct CompletedStep {
    /// The step number within the turn.
    pub step: u32,
    record: StepRecord<'static>,
    ack: oneshot::Sender<StepAck>,
}

impl CompletedStep {
    /// The record to write (what the history gained since the last journal record) and
    /// its acknowledgement, so the session task can write the one and answer the other
    /// without copying the messages. The ack is sent exactly once.
    pub(crate) fn into_record(self) -> (StepRecord<'static>, oneshot::Sender<StepAck>) {
        (self.record, self.ack)
    }
}

/// The engine's end of the completed-step channel. Bounded
/// ([`COMPLETED_STEPS_CAPACITY`]): a step in flight is one the session has not recorded.
#[derive(Debug, Clone)]
pub struct CompletedSteps(mpsc::Sender<CompletedStep>);

/// The session task's end of the completed-step channel. Dropping it cancels pending
/// acknowledgements: a waiting engine's [`CompletedSteps::complete`] fails.
#[derive(Debug)]
pub struct CompletedStepQueue(mpsc::Receiver<CompletedStep>);

/// A bounded completed-step channel between one engine and its session task.
#[must_use]
pub fn completed_steps() -> (CompletedSteps, CompletedStepQueue) {
    let (tx, rx) = mpsc::channel(COMPLETED_STEPS_CAPACITY);
    (CompletedSteps(tx), CompletedStepQueue(rx))
}

impl CompletedSteps {
    /// Hand `record` to the session task and wait for its acknowledgement: it is written
    /// before the ack. Fails when the session is closing (its queue was dropped).
    pub async fn complete(&self, record: StepRecord<'static>) -> Result<StepAck, EngineStopped> {
        let (ack, rx) = oneshot::channel();
        let step = record.step;
        self.0
            .send(CompletedStep { step, record, ack })
            .await
            .map_err(|_| EngineStopped)?;
        rx.await.map_err(|_| EngineStopped)
    }
}

impl CompletedStepQueue {
    /// The next completed step to record, if one is there now (`None`: nothing now, or
    /// the engine is gone).
    pub fn try_next(&mut self) -> Option<CompletedStep> {
        self.0.try_recv().ok()
    }

    /// The next completed step to record (`None`: the engine is gone).
    pub async fn next(&mut self) -> Option<CompletedStep> {
        self.0.recv().await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::engine::exec::fake::FakeExecutor;
    use crate::engine::{self, EngineConfig, EngineHandle, Event, EventKind, Events};
    use crate::llm::fake::ScriptedLlm;

    const DEADLINE: Duration = Duration::from_secs(20);

    /// What the scripted engine does, one entry per turn.
    enum Script {
        /// Announce a caller tool call and wait for its answer.
        CallCaller {
            id: &'static str,
            name: &'static str,
        },
        /// Wait until the turn is cancelled.
        WaitCancel,
    }

    /// An engine that runs a script instead of a model: it proves the session's half
    /// (admission, caller routing, cancellation, terminal delivery) without either.
    struct ScriptedEngine {
        script: Mutex<VecDeque<Script>>,
        turns: AtomicUsize,
    }

    impl ScriptedEngine {
        fn new(script: Vec<Script>) -> Self {
            Self {
                script: Mutex::new(script.into()),
                turns: AtomicUsize::new(0),
            }
        }

        fn turns(&self) -> usize {
            self.turns.load(Ordering::SeqCst)
        }
    }

    impl AgentEngine for ScriptedEngine {
        fn capabilities(&self) -> EngineCapabilities {
            EngineCapabilities {
                caller_tools: true,
                ..EngineCapabilities::default()
            }
        }

        fn run_turn<'a>(&'a self, cx: &'a mut TurnCx<'_>) -> BoxFuture<'a, TurnResult> {
            Box::pin(async move {
                self.turns.fetch_add(1, Ordering::SeqCst);
                let next = self.script.lock().expect("script").pop_front();
                match next {
                    Some(Script::CallCaller { id, name }) => {
                        let outcome = cx.wait_caller(id, name, json!({"q": "hi"})).await;
                        assert_eq!(outcome.id, id);
                        TurnResult::done()
                    }
                    Some(Script::WaitCancel) => {
                        cx.cancelled().await;
                        TurnResult::new(TurnOutcome::Interrupted)
                    }
                    None => TurnResult::done(),
                }
            })
        }
    }

    struct Rig {
        handle: EngineHandle,
        events: Events,
        seen: Vec<Event>,
    }

    impl Rig {
        async fn next(&mut self) -> Event {
            let ev = tokio::time::timeout(DEADLINE, self.events.recv())
                .await
                .expect("an event before the deadline")
                .expect("the event stream is open");
            self.seen.push(ev.clone());
            ev
        }

        async fn until(&mut self, stop: impl Fn(&EventKind) -> bool) -> Event {
            loop {
                let ev = self.next().await;
                if stop(&ev.kind) {
                    return ev;
                }
            }
        }
    }

    /// A step record of a turn, as the native loop builds one.
    fn record(step: u32) -> StepRecord<'static> {
        StepRecord {
            ts: "2026-12-18T00:00:00Z".into(),
            turn: 1,
            step,
            model: "fake-model".into(),
            base: step as usize,
            messages: std::borrow::Cow::Owned(vec![
                json!({"role": "user", "content": format!("step {step}")}),
            ]),
            totals: crate::cost::UsageTotals::default(),
            compaction: None,
            provider: None,
        }
    }

    /// A completed step is acknowledged exactly once, and a step nobody acknowledges
    /// (or a closed session) ends the engine's wait instead of hanging it.
    #[tokio::test]
    async fn completed_steps_are_acknowledged_or_cancelled() {
        let (steps, mut queue) = completed_steps();
        let sending = tokio::spawn({
            let steps = steps.clone();
            async move { steps.complete(record(3)).await }
        });
        let step = queue.next().await.expect("a step");
        assert_eq!(step.step, 3);
        let (rec, reply) = step.into_record();
        assert_eq!(rec.step, 3);
        assert_eq!(rec.messages.len(), 1);
        reply.send(StepAck::Recorded).unwrap();
        assert_eq!(sending.await.unwrap(), Ok(StepAck::Recorded));

        // Dropped without an acknowledgement: the engine does not wait forever.
        let sending = tokio::spawn({
            let steps = steps.clone();
            async move { steps.complete(record(4)).await }
        });
        let step = queue.next().await.expect("a step");
        drop(step);
        assert_eq!(sending.await.unwrap(), Err(EngineStopped));

        // A refusal reaches the engine as it is.
        let sending = tokio::spawn({
            let steps = steps.clone();
            async move { steps.complete(record(5)).await }
        });
        let step = queue.next().await.expect("a step");
        let (_, reply) = step.into_record();
        reply.send(StepAck::NotSaved).unwrap();
        assert_eq!(sending.await.unwrap(), Ok(StepAck::NotSaved));

        // A step the session never takes is cancelled when the queue closes, even while
        // the engine keeps its end of the channel.
        let sending = tokio::spawn({
            let steps = steps.clone();
            async move { steps.complete(record(6)).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(queue);
        assert_eq!(sending.await.unwrap(), Err(EngineStopped));

        // The session closed: nothing more can be sent.
        assert_eq!(steps.complete(record(7)).await, Err(EngineStopped));
    }

    /// The whole path through the public handle: a prompt, a caller tool wait and answer,
    /// a cancelled turn, and close. One terminal event per turn, one close, no gaps.
    #[tokio::test]
    async fn a_scripted_engine_drives_turns_and_the_session_keeps_its_guarantees() {
        let llm = Arc::new(ScriptedLlm::new(Vec::new()));
        let exec = Arc::new(FakeExecutor::new());
        let engine = Arc::new(ScriptedEngine::new(vec![
            Script::CallCaller {
                id: "c1",
                name: "lookup",
            },
            Script::WaitCancel,
        ]));
        let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
        cfg.caller_tools = ["lookup".to_owned()].into_iter().collect();
        let (handle, events) = engine::start_with(
            cfg,
            EngineServices {
                engine: Some(engine.clone()),
                context: None,
            },
        );
        let mut rig = Rig {
            handle,
            events,
            seen: Vec::new(),
        };
        rig.until(|k| matches!(k, EventKind::Ready { .. })).await;

        // Turn 1: a caller tool waits, the answer comes back as its result.
        rig.handle.prompt("hi").unwrap();
        rig.until(|k| matches!(k, EventKind::TurnStarted { turn: 1 }))
            .await;
        let waiting = rig
            .until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
            .await;
        let EventKind::ToolCallWaiting { id, name, .. } = waiting.kind else {
            unreachable!()
        };
        assert_eq!((id.as_str(), name.as_str()), ("c1", "lookup"));
        rig.handle
            .submit_tool_result("c1", json!("answer"), false)
            .unwrap();
        let finished = rig
            .until(|k| matches!(k, EventKind::ToolCallFinished { .. }))
            .await;
        let EventKind::ToolCallFinished { outcome, .. } = finished.kind else {
            unreachable!()
        };
        assert_eq!(outcome.id, "c1");
        assert_eq!(outcome.output, json!("answer"));
        let done = rig
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await;
        assert!(matches!(
            done.kind,
            EventKind::TurnFinished {
                turn: 1,
                outcome: TurnOutcome::Done,
                ..
            }
        ));

        // Turn 2: cancelled, and still exactly one terminal event.
        rig.handle.prompt("wait").unwrap();
        rig.until(|k| matches!(k, EventKind::TurnStarted { turn: 2 }))
            .await;
        // This engine declares no steering: the message is refused while the turn runs.
        assert_eq!(rig.handle.steer("x").await, Ok(engine::Steered::NotTaken));
        rig.handle.cancel().unwrap();
        let end = rig
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await;
        assert!(matches!(
            end.kind,
            EventKind::TurnFinished {
                turn: 2,
                outcome: TurnOutcome::Interrupted,
                ..
            }
        ));

        // Close: one Closed, then the stream ends.
        rig.handle.close().unwrap();
        rig.until(|k| matches!(k, EventKind::Closed { .. })).await;
        assert!(
            tokio::time::timeout(DEADLINE, rig.events.recv())
                .await
                .unwrap()
                .is_none()
        );

        // Gapless, one terminal per turn, and neither the model nor the sandbox ran.
        let seqs: Vec<u64> = rig.seen.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
        assert_eq!(
            rig.seen
                .iter()
                .filter(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
                .count(),
            2
        );
        assert_eq!(
            rig.seen
                .iter()
                .filter(|e| matches!(e.kind, EventKind::Closed { .. }))
                .count(),
            1
        );
        assert_eq!(engine.turns(), 2);
        assert!(llm.requests().is_empty());
        assert!(exec.calls().is_empty());
    }
}
