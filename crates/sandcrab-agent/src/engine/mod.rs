//! The session engine: one task per session owns the conversation history and the tool
//! executor (the sandbox). Front ends never call into it; they send [`Op`]s and read an
//! ordered stream of [`Event`]s. The REPL renders the events, tests assert on them, and a
//! machine interface can serialise them.
//!
//! Nothing in this module tree touches a terminal, parses a command line or names a
//! backend: tools run through a [`ToolExecutor`], the model through an
//! [`LlmClient`](crate::llm::LlmClient).
//!
//! ```text
//!   front end ── Op ──▶ ┌────────────── engine task ──────────────┐
//!                       │ history · usage · session store         │ ── LlmClient ──▶ model
//!   front end ◀─ Event ─│ prompt → model → tools → model … → end  │ ── ToolExecutor ▶ sandbox
//!                       └─────────────────────────────────────────┘
//! ```
//!
//! The engine is also the one writer of the session's journal ([`crate::store`]): every
//! assistant message and every round of tool results is appended as it completes, and the
//! turn is closed in it right before [`EventKind::TurnFinished`].

mod bash;
pub mod budget;
pub(crate) mod caller;
pub mod compact;
pub mod context;
pub mod events;
pub mod exec;
pub mod history;
mod journal;
pub mod timing;
mod turn;

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

pub use self::budget::Budget;
use self::caller::{CallerAnswer, PendingCallerCalls};
pub use self::context::{ContextConfig, ContextUsage};
use self::events::{EventLog, EventSource, StoreEvents};
pub use self::events::{Events, TryRecvError};
pub use self::exec::{
    CancelSource, CancelToken, DEFAULT_CANCEL_GRACE, DEFAULT_CLOSE_WAIT, ExecutorInfo, IdleStop,
    SandboxExecutor, SandboxSlot, SandboxSpawner, ToolCallRef, ToolExecutor,
};
pub use self::timing::{StepTimings, ToolTiming, TurnTimings};
pub(crate) use self::turn::Session;
use self::turn::TurnStop;
use crate::cost::UsageTotals;
use crate::llm::{ErrorClass, LlmClient, Usage};
use crate::ports::engine::EngineServices;
use crate::ports::store::{JournalWriter, SessionStore};
use crate::store::{LoadedSession, SessionHeader, SessionSummary, StoreError};
use crate::tools::ToolOutcome;

/// An operation a front end sends to the engine.
#[derive(Debug)]
pub enum Op {
    /// Start a user turn. Rejected (an [`EventKind::Error`]) while a turn is running.
    Prompt { content: String },
    /// Run a turn from an existing user message, such as a batch of tool results.
    Continue,
    /// Stop the running turn. A model request is dropped. Running tool calls are told to
    /// stop where they run (in the sandbox) and get [`EngineConfig::cancel_wait`] to return
    /// what they have; those that do not are dropped and answered as interrupted. So
    /// [`EventKind::TurnFinished`] follows within that wait. A second `Cancel` during the
    /// wait ends it at once. No effect between turns.
    Cancel,
    /// Forget the conversation; the sandbox stays. Rejected while a turn is running.
    Reset,
    /// A copy of the conversation as it would be sent to the model. Answered between turns.
    History(oneshot::Sender<Vec<Value>>),
    /// Set or clear the stored title, even during a turn.
    SetTitle {
        title: Option<String>,
        reply: oneshot::Sender<Result<SessionSummary, StoreError>>,
    },
    /// End the session: cancel the running turn, destroy the sandbox, emit
    /// [`EventKind::Closed`]. Dropping every [`EngineHandle`] does the same.
    Close,
    /// A user message for the running turn. It joins the conversation at the turn's next
    /// step boundary: after the results of the running tool calls, or after an answer that
    /// would have ended the turn, which then runs one more step. Messages that wait for the
    /// same boundary are taken together, in order.
    ///
    /// `reply` says which of the two happened, once. Dropping its receiver before that
    /// takes the message back.
    Steer {
        content: String,
        reply: oneshot::Sender<Steered>,
    },
    /// Compact the conversation now ([`compact`]). Answered with
    /// [`EventKind::Compacted`] or [`EventKind::Error`]. Rejected while a turn is running;
    /// [`Op::Cancel`] stops it.
    Compact,
    /// Atomically submit the answers of a caller-tool continuation.
    ToolResults {
        answers: Vec<(String, Value, bool)>,
        reply: oneshot::Sender<Result<(), Vec<String>>>,
    },
    /// The answer to a call of one of the caller's own tools
    /// ([`EngineConfig::caller_tools`]) that waits for it ([`EventKind::ToolCallWaiting`]).
    /// `output` is the tool's result (a string is sent to the model as it is); `is_error`
    /// marks it as a failed call. An answer no call waits for (an unknown id, one answered
    /// already, timed out, or of a turn that ended) is answered with an [`EventKind::Error`].
    ToolResult {
        id: String,
        output: Value,
        is_error: bool,
    },
}

impl Op {
    fn name(&self) -> &'static str {
        match self {
            Self::Prompt { .. } => "prompt",
            Self::Continue => "continue",
            Self::Cancel => "cancel",
            Self::Reset => "reset",
            Self::History(_) => "history",
            Self::SetTitle { .. } => "set_title",
            Self::Close => "close",
            Self::Steer { .. } => "steer",
            Self::Compact => "compact",
            Self::ToolResults { .. } => "tool_results",
            Self::ToolResult { .. } => "tool_result",
        }
    }
}

/// What became of an [`Op::Steer`] message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steered {
    /// It is in the conversation, as a user message, and goes to the model with the next
    /// request. From here on it is like the turn's prompt: it stays when the turn ends
    /// before that request (a cancel, or a budget that a compaction used up) or fails.
    /// [`Notice::RolledBack`] removes it with the turn; after a compaction in the same turn,
    /// only what followed the compaction is removed, so an earlier message stays.
    Taken,
    /// It is not in the conversation and never will be: it is blank (a provider may refuse
    /// that, which would cost the turn), no turn was running, or the turn ended first (its
    /// last answer, a cancel, a limit, a failure). The caller still has it.
    NotTaken,
}

/// How a user turn ended. Serialised as `{"type": "done"}`, `{"type": "failed", "message": ..}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "message", rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The model finished (`end_turn`).
    Done,
    MaxTurns,
    /// The model declined (`stop_reason: refusal`).
    Refused,
    /// Cancelled ([`Op::Cancel`]).
    Interrupted,
    /// The sandbox is gone or never came up; the session cannot continue.
    SandboxLost(String),
    /// The API failed after retries.
    Failed(String),
    /// The conversation does not fit the model's context window and compacting it did not
    /// help. What the turn did up to there is kept; the session stays usable.
    ContextFull(String),
    /// A cap on what one prompt may spend was reached ([`Budget`]). The message starts
    /// with the cap's name ([`budget::limit_of`]): `retries`, `wall_time`, `tokens`, `cost`.
    BudgetExceeded(String),
    /// The model repeated the same tool calls with the same results
    /// ([`Budget::loop_limit`]).
    LoopDetected(String),
}

/// Why a conversation was compacted. Serialised as `"auto"`, `"manual"`, `"overflow"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactReason {
    /// It reached the threshold ([`ContextConfig::compact_at_pct`]).
    Auto,
    /// [`Op::Compact`].
    Manual,
    /// The provider refused a request as too long for the model.
    Overflow,
}

impl CompactReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Overflow => "overflow",
        }
    }
}

/// How the engine reduced the conversation at a compaction trigger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactMethod {
    Stubbed,
    #[default]
    Summary,
    Dropped,
}

impl CompactMethod {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stubbed => "stubbed",
            Self::Summary => "summary",
            Self::Dropped => "dropped",
        }
    }
}

/// Why the engine stopped a sandbox the session goes on without. Serialised as `"idle"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStopReason {
    /// No turn used it for [`EngineConfig::sandbox_idle_timeout`].
    Idle,
}

/// What the model is told with the first prompt after a resume.
pub const RESUME_NOTE: &str = "[This session was resumed in a new sandbox. Processes started \
    earlier are gone, and so is everything outside the mounts ($HOME, /tmp, packages installed \
    system-wide). The mounted directories are as they were left, unless they were changed from \
    outside in the meantime: look before you rely on what you remember.]";

/// What the model is told with the first prompt after its sandbox was stopped while idle
/// ([`EngineConfig::sandbox_idle_timeout`]).
pub const IDLE_RESTART_NOTE: &str = "[The sandbox was stopped while this session was idle. \
    The next tool call starts a fresh sandbox: processes started earlier are gone, and so is \
    everything outside the mounts ($HOME, /tmp, packages installed system-wide). The mounted \
    directories are as they were left, unless they were changed from outside in the meantime: \
    look before you rely on what you remember.]";

/// What a cancelled turn was doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "during", rename_all = "snake_case")]
pub enum InFlight {
    /// A model request: `blocks` content blocks had started when it was dropped. Nothing of
    /// that response is kept in the history.
    Model { step: u32, blocks: usize },
    /// Tool calls: `(id, name)` of those that had not returned when the cancel came.
    Tools {
        step: u32,
        running: Vec<(String, String)>,
        /// Ids of the `running` calls that had still not returned when the wait ended: the
        /// engine dropped them. For `bash` that closes its connection, and `crabd` stops
        /// the command then; any other tool finishes what it was doing. Empty when every
        /// call returned in time (its result is in the history, marked `cancelled` if it
        /// was stopped).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unconfirmed: Vec<String>,
    },
}

/// Something the engine did on its own that a person would want to know. Serialised as
/// `{"notice": "max_tokens_continue"}`, `{"notice": "refused", "category": ..}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "notice", rename_all = "snake_case")]
pub enum Notice {
    /// `max_tokens` cut a response; the model is asked to continue.
    MaxTokensContinue,
    /// `max_tokens` cut a tool call; it was not run.
    MaxTokensToolTruncated,
    /// The API rejected an image; the request is retried without it.
    ImageRejected,
    /// A turn the API rejected was removed from the history.
    RolledBack,
    /// Old images were replaced by placeholders to bound the history.
    ImagesElided,
    /// The model declined the request.
    Refused { category: String },
    /// The turn stopped at the limit of model calls per turn.
    MaxTurns { max: u32 },
}

/// One event. `seq` starts at 1 and has no gaps: events arrive in `seq` order. A resumed
/// session goes on from the `seq` its stored events end at.
///
/// Serialised as one flat JSON object: `session`, `seq`, `at_us` (microseconds since the
/// engine started), then the kind's `type` and fields (`{"session": "..", "seq": 3,
/// "at_us": 1200, "type": "text_delta", "text": "hi"}`). Durations are microseconds, in
/// fields named `*_us`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    #[serde(with = "events::arc_str")]
    pub session: Arc<str>,
    pub seq: u64,
    /// Time since the engine started.
    #[serde(rename = "at_us", with = "events::micros")]
    pub at: Duration,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// The engine accepts operations. `startup` is the time since the process started, when
    /// the front end said when that was.
    Ready {
        #[serde(rename = "startup_us", with = "events::opt_micros")]
        startup: Option<Duration>,
    },
    /// Tool calls can run. May arrive at any point, a running turn included. With a lazy
    /// executor ([`ToolExecutor::is_lazy`]) it comes inside the turn whose call started the
    /// sandbox, again after each [`EventKind::SandboxStopped`].
    SandboxReady {
        info: ExecutorInfo,
    },
    /// Tool calls will never run: the session cannot do its work. With a lazy executor
    /// ([`ToolExecutor::is_lazy`]): this start failed, and the turn that needed it ends.
    SandboxFailed {
        message: String,
    },
    /// The sandbox `id`, reported in [`EventKind::SandboxReady`], was destroyed and the
    /// session goes on: the next call that needs a sandbox starts a new one (a new
    /// [`EventKind::SandboxReady`]).
    SandboxStopped {
        id: String,
        reason: SandboxStopReason,
    },
    TurnStarted {
        turn: u64,
    },
    /// A content block of the model's response began (`text`, `thinking`, `tool_use`, ...).
    BlockStarted {
        kind: String,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    BlockFinished {
        kind: String,
    },
    /// The model request failed and is sent again after `wait`; output of the failed
    /// attempt (deltas already delivered) is void.
    Retry {
        attempt: u32,
        #[serde(rename = "wait_us", with = "events::micros")]
        wait: Duration,
        reason: String,
    },
    /// Token usage of one model response, and how full the context window is with it.
    Usage {
        step: u32,
        model: String,
        usage: Usage,
        #[serde(with = "events::context_usage")]
        context: ContextUsage,
    },
    /// The conversation was compacted. `tokens_*` is what
    /// the conversation takes of the `window` before and after (partly estimated).
    Compacted {
        reason: CompactReason,
        #[serde(default)]
        method: CompactMethod,
        messages_before: usize,
        messages_after: usize,
        tokens_before: u64,
        tokens_after: u64,
        window: u64,
    },
    ToolCallStarted {
        id: String,
        name: String,
        input: Value,
    },
    /// A call of one of the caller's own tools ([`EngineConfig::caller_tools`]): the engine
    /// does not run it, it waits for the answer ([`Op::ToolResult`]) for
    /// [`EngineConfig::caller_tool_timeout`]. A [`EventKind::ToolCallFinished`] follows,
    /// with the answer or the reason there is none.
    ToolCallWaiting {
        id: String,
        name: String,
        input: Value,
    },
    /// The result of a tool call, with how long it took (`outcome.elapsed`) and where in
    /// the turn it ran (`timing`; `None` when the call was not dispatched).
    ToolCallFinished {
        #[serde(with = "events::arc")]
        outcome: Arc<ToolOutcome>,
        timing: Option<ToolTiming>,
    },
    Notice(Notice),
    /// A failed model request (the turn then ends with [`TurnOutcome::Failed`]), a
    /// rejected operation, or a session journal that could not be written (the session
    /// goes on, unsaved).
    Error {
        message: String,
    },
    /// The turn is over and, when the session has a store, its messages are on disk.
    TurnFinished {
        turn: u64,
        outcome: TurnOutcome,
        /// Token usage of the turn.
        usage: Usage,
        timings: TurnTimings,
        /// Set when the turn was cancelled.
        in_flight: Option<InFlight>,
        /// Set when a model request failed the turn: what kind of failure it was, as the
        /// provider reported it (not read back out of the message).
        failure: Option<ErrorClass>,
    },
    /// The conversation was forgotten ([`Op::Reset`]).
    HistoryReset,
    /// Last event: the session is over.
    Closed {
        /// The sandbox that was destroyed, if one was up.
        sandbox: Option<String>,
        destroy_error: Option<String>,
    },
}

/// Ordered event output, shared by the engine task and its sandbox watcher. When the last
/// one drops, the event stream ends.
#[derive(Debug)]
pub(crate) struct Emitter {
    session: Arc<str>,
    started: Instant,
    log: Arc<EventLog>,
}

impl Emitter {
    pub(crate) fn emit(&self, kind: EventKind) {
        // Readers that stopped listening do not stop the session.
        self.log.push(|seq| Event {
            session: self.session.clone(),
            seq,
            at: self.started.elapsed(),
            kind,
        });
    }

    /// An emitter of a session that is not saved, with no reader yet.
    #[cfg(test)]
    pub(crate) fn unsaved(session: &str) -> Self {
        Self {
            session: Arc::from(session),
            started: Instant::now(),
            log: Arc::new(EventLog::new(0, None, None)),
        }
    }

    /// A reader of the events emitted so far, for tests that hold the emitter.
    #[cfg(test)]
    pub(crate) fn events(&self) -> Events {
        Events::new(self.log.clone(), 0)
    }

    /// The session's journal was written: its events are saved from here on (those held
    /// until now first). Cheap to call again.
    pub(crate) fn journal_started(&self) {
        self.log.begin_saving(&self.session, self.started.elapsed());
    }

    /// The session's journal is no longer written: its events are not either.
    pub(crate) fn stop_saving(&self) {
        self.log.stop_saving();
    }
}

impl Drop for Emitter {
    fn drop(&mut self) {
        self.log.end();
    }
}

/// Everything a session needs. The front end has already validated mounts and chosen the
/// backend; the executor may still be starting.
pub struct EngineConfig {
    pub session_id: String,
    pub llm: Arc<dyn LlmClient>,
    pub exec: Arc<dyn ToolExecutor>,
    /// System prompt: fixed for the session (it is the cached prefix).
    pub system: String,
    /// Tool definitions in API shape: fixed for the session.
    pub tools: Vec<Value>,
    /// The session's deferred tools, behind `tool_search` / `tool_call` (which must then be
    /// in `tools`). Front ends build it with [`crate::catalog::ToolCatalog::build`] and set
    /// it themselves; [`EngineConfig::new`] leaves it `None` and `tools` as given.
    pub deferred: Option<Arc<crate::catalog::ToolCatalog>>,
    /// Model calls per user turn.
    pub max_turns: u32,
    /// Messages to start from (a resumed conversation). Empty for a new session.
    pub history: Vec<Value>,
    /// Usage so far (a resumed conversation).
    pub usage: UsageTotals,
    /// Turns run so far (a resumed conversation): the next turn is `turns + 1`.
    pub turns: u64,
    /// The session's storage: its one journal writer, and the store it came from.
    /// `history` must be what the journal holds (only later changes are written).
    /// `None`: the session is not saved.
    pub store: Option<SessionStorage>,
    /// Texts put in front of the first user message of a conversation (at the start and
    /// after a reset), each as its own content block: project instruction files, the skill
    /// index. They are part of the history from then on, so the system prompt and the cached
    /// prefix do not move. Empty texts are skipped.
    pub preamble: Vec<String>,
    /// Texts put in front of the next user message, once, each as its own content block (a
    /// resume says the sandbox is new, and what changed in the skills).
    pub prompt_notes: Vec<String>,
    /// When the process started, for the `startup` mark of [`EventKind::Ready`].
    pub process_start: Option<Instant>,
    /// After [`Op::Cancel`]: how long running tool calls get to stop and return.
    pub cancel_wait: Duration,
    /// The context window: its size, when to compact, how large a tool result may be.
    pub context: ContextConfig,
    /// What one prompt may spend besides `max_turns` model calls.
    pub budget: Budget,
    /// Names of tools the caller runs: their calls are announced with
    /// [`EventKind::ToolCallWaiting`] and answered with [`Op::ToolResult`], never sent to
    /// `exec`. Their definitions are in `tools` with the others.
    pub caller_tools: HashSet<String>,
    /// How long a call of a caller tool waits for its answer. Past that it is answered as
    /// an error (`caller_tool_timeout`) and the turn goes on.
    pub caller_tool_timeout: Duration,
    /// With a lazy executor ([`ToolExecutor::is_lazy`]): stop its sandbox after this long
    /// with no turn running ([`EventKind::SandboxStopped`]). The next prompt then carries
    /// [`IDLE_RESTART_NOTE`]. Never during a turn. `None`: the sandbox stays up.
    pub sandbox_idle_timeout: Option<Duration>,
}

/// The limits a front end is configured with and hands to every session it starts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    pub context: ContextConfig,
    pub budget: Budget,
}

/// Default for [`EngineConfig::cancel_wait`].
pub const DEFAULT_CANCEL_WAIT: Duration = Duration::from_secs(2);

/// Default for [`EngineConfig::caller_tool_timeout`].
pub const DEFAULT_CALLER_TOOL_TIMEOUT: Duration = Duration::from_secs(300);

impl EngineConfig {
    /// Apply session policy independently of the front end that supplied it.
    pub(crate) fn apply_policy(&mut self, limits: &Limits, owned: crate::host_mode::HostOwned) {
        self.context = limits.context.clone();
        self.context.compaction_disabled |= owned.compaction;
        self.budget = limits.budget.clone();
    }

    /// Restore the three parts of the journal checkpoint together. Transport
    /// replay and provider migration happen before handing the checkpoint here.
    pub(crate) fn restore(&mut self, loaded: LoadedSession) {
        self.history = loaded.messages;
        self.usage = loaded.totals;
        self.turns = loaded.turns;
    }

    pub(crate) fn resume_skills(
        &mut self,
        skills: &crate::skills::Skills,
        owned: crate::host_mode::HostOwned,
    ) {
        if !owned.skills {
            self.prompt_notes.extend(skills.update_since(&self.history));
        }
    }

    #[must_use]
    pub fn new(
        llm: Arc<dyn LlmClient>,
        exec: Arc<dyn ToolExecutor>,
        system: impl Into<String>,
        tools: Vec<Value>,
    ) -> Self {
        Self {
            session_id: crate::store::new_session_id(),
            llm,
            exec,
            system: system.into(),
            tools,
            deferred: None,
            max_turns: 100,
            history: Vec::new(),
            usage: UsageTotals::default(),
            turns: 0,
            store: None,
            preamble: Vec::new(),
            prompt_notes: Vec::new(),
            process_start: None,
            cancel_wait: DEFAULT_CANCEL_WAIT,
            context: ContextConfig::default(),
            budget: Budget::default(),
            caller_tools: HashSet::new(),
            caller_tool_timeout: DEFAULT_CALLER_TOOL_TIMEOUT,
            sandbox_idle_timeout: None,
        }
    }
}

/// A session's storage as one handle: the store it lives in and its one journal writer.
///
/// Both come from the same [`SessionStore`] call ([`SessionStore::create`],
/// [`SessionStore::resume_locked`] or [`SessionStore::resume`]), so a writer can never be
/// paired with an unrelated history. Set it as [`EngineConfig::store`], with
/// [`EngineConfig::session_id`] naming the session.
pub struct SessionStorage {
    store: Arc<dyn SessionStore>,
    writer: Box<dyn JournalWriter>,
}

impl SessionStorage {
    /// A store and the writer it just handed out.
    #[must_use]
    pub fn new(store: Arc<dyn SessionStore>, writer: Box<dyn JournalWriter>) -> Self {
        Self { store, writer }
    }

    /// Start a new session's journal in `store`: nothing is stored until its first record.
    pub fn create(store: Arc<dyn SessionStore>, header: SessionHeader) -> Result<Self, StoreError> {
        let (_, writer) = store.create(header)?;
        Ok(Self { store, writer })
    }

    /// Lock and read the session `id` in `store`, and continue it.
    pub fn resume_locked(
        store: Arc<dyn SessionStore>,
        id: &str,
    ) -> Result<(LoadedSession, Self), StoreError> {
        let (loaded, writer) = store.resume_locked(id)?;
        Ok((loaded, Self { store, writer }))
    }

    /// Continue the journal an earlier [`SessionStore::load`] read (`valid_len` is what it
    /// saw).
    pub fn resume(
        store: Arc<dyn SessionStore>,
        id: &str,
        valid_len: u64,
    ) -> Result<Self, StoreError> {
        let writer = store.resume(id, valid_len)?;
        Ok(Self { store, writer })
    }

    /// Continue the journal an earlier [`SessionStore::load`] read, by the loaded
    /// session's own path (a recovered journal keeps the file it came from).
    pub fn resume_loaded(
        store: Arc<dyn SessionStore>,
        loaded: &LoadedSession,
    ) -> Result<Self, StoreError> {
        let writer = store.resume_loaded(loaded)?;
        Ok(Self { store, writer })
    }

    /// The store this session lives in.
    #[must_use]
    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    /// The session's journal writer.
    pub fn journal(&self) -> &dyn JournalWriter {
        self.writer.as_ref()
    }

    /// The session's journal writer, to append to it.
    pub fn journal_mut(&mut self) -> &mut dyn JournalWriter {
        self.writer.as_mut()
    }

    /// Take the writer: the engine's session owns it from then on.
    #[must_use]
    pub fn into_journal(self) -> Box<dyn JournalWriter> {
        self.writer
    }
}

/// The engine is gone (it closed, or its task died).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the session engine has stopped")]
pub struct EngineStopped;

/// A live session could not change its title.
#[derive(Debug, thiserror::Error)]
pub enum SetTitleError {
    #[error(transparent)]
    Stopped(#[from] EngineStopped),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Sends operations to one session. Cloneable; the session closes when the last one drops.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    compaction: Arc<tokio::sync::RwLock<()>>,
    session: Arc<str>,
    ops: mpsc::UnboundedSender<Op>,
    log: Arc<EventLog>,
}

impl EngineHandle {
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// A new reader of the session's events: those with a `seq` above `after_seq`, in
    /// order, through [`EventKind::Closed`]. `0` replays from the first event (of the
    /// first run, for a resumed session with stored events); a reader may attach at any
    /// time, after the session closed too. Readers do not slow each other down.
    #[must_use]
    pub fn subscribe(&self, after_seq: u64) -> Events {
        Events::new(self.log.clone(), after_seq)
    }

    pub fn send(&self, op: Op) -> Result<(), EngineStopped> {
        self.ops.send(op).map_err(|_| EngineStopped)
    }

    pub fn prompt(&self, content: impl Into<String>) -> Result<(), EngineStopped> {
        self.send(Op::Prompt {
            content: content.into(),
        })
    }

    /// Send a user message into the running turn ([`Op::Steer`]) and wait until it is taken
    /// or cannot be. [`EngineStopped`]: the session is over and did not take it.
    ///
    /// Keep waiting for the answer: a caller that drops this future just as the message is
    /// taken does not learn whether it was.
    pub async fn steer(&self, content: impl Into<String>) -> Result<Steered, EngineStopped> {
        let (reply, result) = oneshot::channel();
        self.send(Op::Steer {
            content: content.into(),
            reply,
        })?;
        result.await.map_err(|_| EngineStopped)
    }

    pub fn continue_turn(&self) -> Result<(), EngineStopped> {
        self.send(Op::Continue)
    }

    pub fn cancel(&self) -> Result<(), EngineStopped> {
        self.send(Op::Cancel)
    }

    pub fn reset(&self) -> Result<(), EngineStopped> {
        self.send(Op::Reset)
    }

    pub fn compact(&self) -> Result<(), EngineStopped> {
        self.send(Op::Compact)
    }

    pub fn close(&self) -> Result<(), EngineStopped> {
        self.send(Op::Close)
    }

    /// Submit a batch atomically. Refusal names every unavailable call.
    pub async fn submit_tool_results(
        &self,
        answers: Vec<(String, Value, bool)>,
    ) -> Result<Result<(), Vec<String>>, EngineStopped> {
        let (reply, result) = oneshot::channel();
        let _ready = self.compaction.read().await;
        self.send(Op::ToolResults { answers, reply })?;
        result.await.map_err(|_| EngineStopped)
    }

    /// Answer the caller tool call `id` ([`Op::ToolResult`]).
    pub fn submit_tool_result(
        &self,
        id: impl Into<String>,
        output: Value,
        is_error: bool,
    ) -> Result<(), EngineStopped> {
        self.send(Op::ToolResult {
            id: id.into(),
            output,
            is_error,
        })
    }

    /// Set or clear this session's title without waiting for the turn to finish.
    pub async fn set_title(&self, title: Option<&str>) -> Result<SessionSummary, SetTitleError> {
        let (reply, result) = oneshot::channel();
        self.send(Op::SetTitle {
            title: title.map(str::to_owned),
            reply,
        })?;
        Ok(result.await.map_err(|_| EngineStopped)??)
    }

    /// The conversation, once no turn is running.
    pub async fn history(&self) -> Result<Vec<Value>, EngineStopped> {
        let (tx, rx) = oneshot::channel();
        self.send(Op::History(tx))?;
        rx.await.map_err(|_| EngineStopped)
    }
}

/// Start a session: spawns its task on the current Tokio runtime. The events returned are
/// this run's, from its [`EventKind::Ready`] ([`EngineHandle::subscribe`] reads others).
///
/// With a store, the events are also written to it ([`SessionStore::events`]); a resumed
/// session's go on from the last `seq` stored there.
pub fn start(cfg: EngineConfig) -> (EngineHandle, Events) {
    start_with(cfg, EngineServices::default())
}

/// [`start`], with the session's services chosen by the caller: its engine and its
/// context policy. Front ends all go through [`start`] and its defaults; this is the one
/// assembly path a test (or a future host) uses to substitute one.
pub(crate) fn start_with(cfg: EngineConfig, services: EngineServices) -> (EngineHandle, Events) {
    let (ops_tx, ops_rx) = mpsc::unbounded_channel();
    let session: Arc<str> = Arc::from(cfg.session_id.as_str());
    let (last, sink, source, unsaved) = match &cfg.store {
        None => (0, None, None, None),
        Some(storage) => {
            let journal_started = storage.journal().started();
            let (last, sink) = storage.store().events(&cfg.session_id, journal_started);
            let source = Some(
                Arc::new(StoreEvents::new(storage.store(), cfg.session_id.clone()))
                    as Arc<dyn EventSource>,
            );
            match sink {
                Ok(sink) => (last, sink, source, None),
                Err(e) => (last, None, source, Some(e.to_string())),
            }
        }
    };
    let log = Arc::new(EventLog::new(last, sink, source));
    let out = Arc::new(Emitter {
        session: session.clone(),
        started: Instant::now(),
        log: log.clone(),
    });
    let events = Events::new(log.clone(), last);
    let compaction = Arc::default();
    tokio::spawn(run(
        cfg,
        ops_rx,
        out,
        unsaved,
        Arc::clone(&compaction),
        services,
    ));
    (
        EngineHandle {
            compaction,
            session,
            ops: ops_tx,
            log,
        },
        events,
    )
}

async fn run(
    cfg: EngineConfig,
    mut ops: mpsc::UnboundedReceiver<Op>,
    out: Arc<Emitter>,
    unsaved: Option<String>,
    compaction: Arc<tokio::sync::RwLock<()>>,
    services: EngineServices,
) {
    let startup = cfg.process_start.map(|t| t.elapsed());
    let exec = cfg.exec.clone();
    let idle_timeout = cfg.sandbox_idle_timeout;
    let EngineServices { engine, context } = services;
    let mut s = match (context, engine) {
        (None, None) => Session::new(cfg, out.clone(), compaction),
        (context, engine) => Session::assemble(cfg, out.clone(), compaction, context, engine),
    };
    let pending = s.caller_calls();
    let steers = s.steers();
    out.emit(EventKind::Ready { startup });
    if let Some(e) = unsaved {
        out.emit(EventKind::Error {
            message: format!("the session's events are not saved: {e}"),
        });
    }

    // Report the sandbox as soon as it is up (or failed), whatever the session is doing. A
    // lazy one is not started here: the turn whose call starts it reports it.
    let watcher = (!exec.is_lazy()).then(|| {
        let (exec, out) = (exec.clone(), out.clone());
        tokio::spawn(async move {
            out.emit(match exec.ready().await {
                Ok(info) => EventKind::SandboxReady { info },
                Err(message) => EventKind::SandboxFailed { message },
            });
        })
    });

    let mut deferred: VecDeque<Op> = VecDeque::new();
    let mut closing = false;
    // The end of the last turn (or compaction): what the idle timer counts from.
    let mut idle_since = tokio::time::Instant::now();
    while !closing {
        let op = match deferred.pop_front() {
            Some(op) => op,
            None => {
                // Between turns only: a running turn is in the arm below, never here.
                let stop_at = idle_timeout
                    .filter(|_| s.sandbox_active())
                    .map(|d| idle_since + d);
                let idle = async {
                    match stop_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    // An operation that is there goes first.
                    biased;
                    op = ops.recv() => match op {
                        Some(op) => op,
                        None => break,
                    },
                    () = idle => {
                        s.stop_idle_sandbox().await;
                        // A sandbox it found still starting is tried again a timeout later.
                        idle_since = tokio::time::Instant::now();
                        continue;
                    }
                }
            }
        };
        match op {
            // Operations that take time (model requests) run while the
            // others keep being read, so that they can be cancelled.
            op @ (Op::Prompt { .. } | Op::Continue | Op::Compact) => {
                let (cancel, force) = (CancelSource::new(), CancelSource::new());
                let stop = TurnStop {
                    cancel: cancel.token(),
                    force: force.token(),
                };
                let steerable = !matches!(op, Op::Compact) && s.can_steer();
                // The turn's journal service: a write failure inside it drops the
                // writer, so holding the service does not keep the journal alive.
                let journal = s.journal().clone();
                let work = async {
                    match op {
                        Op::Prompt { content } => s.run_turn(Some(content), &stop).await,
                        Op::Continue => s.run_turn(None, &stop).await,
                        _ => s.run_compact(&stop).await,
                    }
                };
                tokio::pin!(work);
                let mut open = true;
                loop {
                    tokio::select! {
                        () = &mut work => break,
                        op = ops.recv(), if open => match op {
                            // The second cancel stops waiting for the first.
                            Some(Op::Cancel) if cancel.is_cancelled() => force.cancel(),
                            Some(Op::Cancel) => cancel.cancel(),
                            // The sandbox is destroyed next: nothing to wait for.
                            Some(Op::Close) => {
                                cancel.cancel();
                                force.cancel();
                                closing = true;
                            }
                            None => {
                                cancel.cancel();
                                force.cancel();
                                closing = true;
                                open = false;
                            }
                            Some(op @ Op::History(_)) => deferred.push_back(op),
                            Some(Op::SetTitle { title, reply }) => {
                                let _ = reply.send(journal.set_title(&out, title.as_deref()));
                            }
                            Some(Op::ToolResults { answers, reply }) => {
                                let _ = reply.send(batch_result(&pending, answers));
                            }
                            Some(Op::ToolResult { id, output, is_error }) => {
                                tool_result(&out, &pending, id, output, is_error);
                            }
                            Some(Op::Steer { content, reply })
                                if steerable && !content.trim().is_empty() =>
                            {
                                steers.lock().expect("lock").push((content, reply));
                            }
                            Some(Op::Steer { reply, .. }) => {
                                let _ = reply.send(Steered::NotTaken);
                            }
                            Some(op @ (Op::Prompt { .. } | Op::Continue | Op::Reset | Op::Compact)) => {
                                out.emit(EventKind::Error {
                                    message: format!(
                                        "`{}` rejected: a turn is running (cancel it first)",
                                        op.name()
                                    ),
                                });
                            }
                        },
                    }
                }
                // However the turn ended, what it did not take it never will.
                for (_, reply) in steers.lock().expect("lock").drain(..) {
                    let _ = reply.send(Steered::NotTaken);
                }
                idle_since = tokio::time::Instant::now();
            }
            Op::Cancel => {}
            Op::Reset => {
                s.reset();
                out.emit(EventKind::HistoryReset);
            }
            Op::History(reply) => {
                let _ = reply.send(s.messages().to_vec());
            }
            Op::SetTitle { title, reply } => {
                let _ = reply.send(s.journal().set_title(&out, title.as_deref()));
            }
            Op::Steer { reply, .. } => {
                let _ = reply.send(Steered::NotTaken);
            }
            Op::ToolResults { answers, reply } => {
                let _ = reply.send(batch_result(&pending, answers));
            }
            Op::ToolResult {
                id,
                output,
                is_error,
            } => tool_result(&out, &pending, id, output, is_error),
            Op::Close => closing = true,
        }
    }

    s.journal().stop_sync().await;
    s.end();
    drop(s);
    // The watcher only reports; `close` itself waits for a spawn that is still in flight.
    let closed = exec.close().await;
    if let Some(watcher) = watcher {
        watcher.abort();
        let _ = watcher.await;
    }
    let (sandbox, destroy_error) = match closed {
        Ok(id) => (id, None),
        Err(e) => (None, Some(e)),
    };
    out.emit(EventKind::Closed {
        sandbox,
        destroy_error,
    });
}

fn batch_result(
    pending: &PendingCallerCalls,
    answers: Vec<(String, Value, bool)>,
) -> Result<(), Vec<String>> {
    pending.answer_batch(
        answers
            .into_iter()
            .map(|(id, output, is_error)| (id, CallerAnswer { output, is_error }))
            .collect(),
    )
}

fn tool_result(
    out: &Emitter,
    pending: &PendingCallerCalls,
    id: String,
    output: Value,
    is_error: bool,
) {
    if pending
        .answer(&id, CallerAnswer { output, is_error })
        .is_err()
    {
        out.emit(EventKind::Error {
            message: format!(
                "`tool_result` rejected: no tool call `{id}` waits for an answer (unknown id, answered already, timed out, or its turn ended)"
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    /// The engine is a library: no terminal, no command line, no backend names.
    #[test]
    fn engine_sources_have_no_front_end_code() {
        let sources = [
            include_str!("mod.rs").split("#[cfg(test)]").next().unwrap(),
            include_str!("turn.rs"),
            include_str!("exec.rs"),
            include_str!("bash.rs"),
            include_str!("history.rs"),
            include_str!("timing.rs"),
            include_str!("context.rs"),
            include_str!("compact.rs"),
            include_str!("budget.rs"),
            include_str!("events.rs"),
            include_str!("caller.rs"),
            include_str!("journal.rs"),
        ];
        for needle in [
            "crate::ui",
            "crate::cli",
            "crate::session",
            "crate::interrupt",
            "rustyline",
            "clap",
            "println!",
            "eprintln!",
            "std::io::stdout",
            "sandcrab_backend",
            "DockerConfig",
            "LibkrunConfig",
            "FirecrackerConfig",
        ] {
            for (i, src) in sources.iter().enumerate() {
                assert!(!src.contains(needle), "engine source {i} mentions {needle}");
            }
        }
    }
}
