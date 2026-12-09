//! Where tool calls run. The engine only knows [`ToolExecutor`]; the real one is a Sandcrab
//! sandbox ([`SandboxExecutor`], every call through `crabd` by way of `sandcrab-sdk`), which
//! may still be starting when the first model request is already on its way.
//!
//! Cancellation: every call gets the turn's [`CancelToken`]. `bash` runs through the process
//! API (see [`super::bash`]), so a cancel stops its whole process tree in the guest; the
//! other tools cannot be interrupted and run to their end.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sandcrab_sdk::{Sandbox, ToolError};
use serde_json::Value;
use tokio::sync::watch;

use super::bash::{self, BaseEnv};

/// Default for [`SandboxExecutor::cancel_grace`]: how long a cancelled `bash` gets between
/// `SIGTERM` and `SIGKILL`. Well under the engine's cancel wait, so the kill is confirmed.
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_millis(500);
/// Default for [`SandboxExecutor::close_wait`]: how long [`ToolExecutor::close`] waits for a
/// spawn still in flight, and then again for the destroy.
pub const DEFAULT_CLOSE_WAIT: Duration = Duration::from_secs(4);

/// Tells a tool call that its turn was cancelled. Cloneable; never un-cancelled.
#[derive(Debug, Clone)]
pub struct CancelToken(watch::Receiver<bool>);

/// The sending side of [`CancelToken`]s.
#[derive(Debug)]
pub struct CancelSource(watch::Sender<bool>);

impl Default for CancelSource {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelSource {
    #[must_use]
    pub fn new() -> Self {
        Self(watch::channel(false).0)
    }

    #[must_use]
    pub fn token(&self) -> CancelToken {
        CancelToken(self.0.subscribe())
    }

    /// Cancel every token of this source. Idempotent.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
}

impl CancelToken {
    /// A token that is never cancelled (calls outside a turn).
    #[must_use]
    pub fn never() -> Self {
        Self(watch::channel(false).1)
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once cancelled. Never resolves if the source is gone without a cancel.
    pub async fn cancelled(&self) {
        let mut rx = self.0.clone();
        if rx.wait_for(|c| *c).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// What the engine knows about the place tools run in, once it is up.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecutorInfo {
    /// Sandbox id.
    pub id: String,
    pub template: String,
    pub backend: String,
    /// Default working directory.
    pub cwd: String,
    /// Published ports: `(guest port, host address)`.
    pub ports: Vec<(u16, String)>,
    /// Wall time from the spawn request to a sandbox that answers.
    #[serde(rename = "spawn_us", with = "super::events::micros")]
    pub spawn: Duration,
}

/// A tool call as the model made it: what [`ToolExecutor::dispatch_call`] is told besides
/// the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolCallRef<'a> {
    /// The id of the `tool_use` block (the id of the call's start and finish events).
    pub id: &'a str,
    pub name: &'a str,
}

/// Runs tool calls for the engine.
#[async_trait]
pub trait ToolExecutor: Send + Sync + 'static {
    /// Resolves once tool calls can run, or with the reason they never will. Cheap to call
    /// again. The engine awaits it before the first tool call, never before a model request.
    async fn ready(&self) -> Result<ExecutorInfo, String>;

    /// Run one tool call. `Ok` is the tool's JSON result or a rendered, recoverable error
    /// (`{"error": {"code", "message"}}`); `Err` with [`ToolError::fatal`] means the
    /// executor is gone.
    ///
    /// When `cancel` fires, a call that can be stopped stops its work where it runs and
    /// returns what it has, with `"cancelled": true` in the result; a call that cannot be
    /// stopped just runs on. The engine waits a bounded time for either and then drops the
    /// future, which must be safe at any point and must not leave more behind than the
    /// call itself would.
    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError>;

    /// Run a tool call the model made. The engine calls this, after the call's
    /// [`ToolCallStarted`](super::EventKind::ToolCallStarted) event, for every call of a
    /// response; calls it makes on its own behalf (fetching an image a tool named) go to
    /// [`Self::dispatch`]. The default runs the call. An executor that decides per call
    /// (asking for permission, say) overrides it and answers a call it does not run with a
    /// rendered error. `cancel` is the turn's, as for [`Self::dispatch`]: an executor that
    /// waits before it runs the call (for an answer) stops waiting when it fires.
    async fn dispatch_call(
        &self,
        call: ToolCallRef<'_>,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        self.dispatch(call.name, input, cancel).await
    }

    /// Tear down, in bounded time. Returns the id of what was destroyed, if anything was up.
    async fn close(&self) -> Result<Option<String>, String>;

    /// Starts its sandbox on the first [`Self::ready`] (or call) instead of up front, and can
    /// stop it while idle ([`Self::stop_idle`]). The engine then asks for the sandbox only
    /// when a round of calls needs it, and reports it itself.
    fn is_lazy(&self) -> bool {
        false
    }

    /// Whether a call of `name` runs in the sandbox (and so has to wait for it). A tool the
    /// host answers (an MCP server's) does not.
    fn needs_sandbox(&self, _name: &str) -> bool {
        true
    }

    /// Destroy the running sandbox, in bounded time, and stay usable: the next
    /// [`Self::ready`] or call starts a new one. An executor that cannot start again keeps
    /// its sandbox ([`IdleStop::Nothing`]).
    async fn stop_idle(&self) -> Result<IdleStop, String> {
        Ok(IdleStop::Nothing)
    }
}

/// What [`ToolExecutor::stop_idle`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleStop {
    /// Nothing was up.
    Nothing,
    /// The sandbox with this id was destroyed.
    Stopped(String),
    /// A start was still in flight (past [`SandboxExecutor::close_wait`]): nothing was
    /// stopped, and the sandbox comes up when the start ends. Stop it again later.
    Starting,
}

/// Starts a sandbox for a lazy [`SandboxExecutor`]: once at the first call, again after
/// each idle stop.
#[async_trait]
pub trait SandboxSpawner: Send + Sync + 'static {
    async fn spawn(&self) -> Result<Sandbox, String>;
}

fn unavailable(message: impl Into<String>) -> ToolError {
    ToolError {
        code: "sandbox_unavailable".into(),
        message: message.into(),
        fatal: true,
    }
}

#[derive(Debug, Clone)]
enum SpawnState {
    Pending,
    Ready(ExecutorInfo),
    Failed(String),
}

/// One sandbox and what belongs to it alone: a restarted sandbox gets a new one.
struct Running {
    sb: Sandbox,
    /// What `bash` starts from: the environment of this sandbox's `crabd`, asked for once.
    base_env: BaseEnv,
}

impl Running {
    fn new(sb: Sandbox) -> Arc<Self> {
        Arc::new(Self {
            sb,
            base_env: BaseEnv::default(),
        })
    }
}

/// The sandbox, and whether the executor was closed (a sandbox that arrives after that is
/// destroyed at once).
#[derive(Default)]
struct Slot {
    sandbox: Option<Arc<Running>>,
    closed: bool,
}

type Shared = Arc<Mutex<Slot>>;

/// Where a lazy executor's sandbox is: `Cold ⇄ Starting → Running → Cold`, and `Closed`
/// for good from any of them.
enum Life {
    Cold,
    /// One spawn in flight, shared by everyone who waits: its outcome arrives here.
    Starting(watch::Receiver<Option<Result<ExecutorInfo, String>>>),
    Running(Arc<Running>, ExecutorInfo),
    Closed,
}

struct Lazy {
    spawner: Arc<dyn SandboxSpawner>,
    life: Mutex<Life>,
}

enum Mode {
    /// The sandbox is spawned by somebody else, once ([`SandboxExecutor::pending`]).
    Eager {
        state: watch::Receiver<SpawnState>,
        sandbox: Shared,
    },
    /// The executor spawns it when a call needs it ([`SandboxExecutor::lazy`]).
    Lazy(Arc<Lazy>),
}

const CLOSED: &str = "the session is closed";

/// A sandbox that may still be spawning, or (lazy) not be started yet. Tools wait for it;
/// nothing else does.
pub struct SandboxExecutor {
    mode: Mode,
    /// Grace between `SIGTERM` and `SIGKILL` for a cancelled `bash`.
    pub cancel_grace: Duration,
    /// Bound on waiting for a spawn in flight at [`ToolExecutor::close`] and
    /// [`ToolExecutor::stop_idle`], and on the destroy.
    pub close_wait: Duration,
}

/// The other half of [`SandboxExecutor::pending`]: give it the outcome of the spawn.
pub struct SandboxSlot {
    state: watch::Sender<SpawnState>,
    sandbox: Shared,
    requested: Instant,
}

impl std::fmt::Debug for SandboxExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("SandboxExecutor");
        match &self.mode {
            Mode::Eager { state, .. } => d.field("state", &*state.borrow()),
            Mode::Lazy(lazy) => d.field(
                "life",
                &match &*lazy.life.lock().expect("life lock") {
                    Life::Cold => "cold",
                    Life::Starting(_) => "starting",
                    Life::Running(..) => "running",
                    Life::Closed => "closed",
                },
            ),
        };
        d.finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SandboxSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxSlot").finish_non_exhaustive()
    }
}

fn info_of(sb: &Sandbox, spawn: Duration) -> ExecutorInfo {
    ExecutorInfo {
        id: sb.id().to_string(),
        template: sb.template().to_owned(),
        backend: sb.backend().to_string(),
        cwd: sb.default_cwd().display().to_string(),
        ports: sb
            .published_ports()
            .iter()
            .map(|p| (p.guest, p.host.to_string()))
            .collect(),
        spawn,
    }
}

impl SandboxExecutor {
    /// An executor whose sandbox is being spawned by somebody else. The spawn clock starts
    /// now; hand the result to [`SandboxSlot::fulfil`].
    #[must_use]
    pub fn pending() -> (SandboxSlot, Self) {
        let (tx, rx) = watch::channel(SpawnState::Pending);
        let sandbox: Shared = Arc::default();
        (
            SandboxSlot {
                state: tx,
                sandbox: sandbox.clone(),
                requested: Instant::now(),
            },
            Self::with_mode(Mode::Eager { state: rx, sandbox }),
        )
    }

    /// An executor on a sandbox that is already up.
    #[must_use]
    pub fn ready(sandbox: Sandbox) -> Self {
        let (slot, me) = Self::pending();
        slot.fulfil(Ok(sandbox));
        me
    }

    /// An executor that starts no sandbox until a call needs one, then asks `spawner` for
    /// it, and that can stop it while idle and start a new one later
    /// ([`ToolExecutor::stop_idle`]). Calls that arrive while it starts wait for that one
    /// spawn; a spawn that fails leaves it cold, so the next call tries again.
    #[must_use]
    pub fn lazy(spawner: Arc<dyn SandboxSpawner>) -> Self {
        Self::with_mode(Mode::Lazy(Arc::new(Lazy {
            spawner,
            life: Mutex::new(Life::Cold),
        })))
    }

    fn with_mode(mode: Mode) -> Self {
        Self {
            mode,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            close_wait: DEFAULT_CLOSE_WAIT,
        }
    }

    /// The outcome of the spawn; a slot dropped without one counts as a failure.
    async fn settled(state: &watch::Receiver<SpawnState>) -> Result<ExecutorInfo, String> {
        let mut rx = state.clone();
        let state = rx
            .wait_for(|s| !matches!(s, SpawnState::Pending))
            .await
            .map(|s| s.clone());
        match state {
            Ok(SpawnState::Ready(info)) => Ok(info),
            Ok(SpawnState::Failed(m)) => Err(m),
            Ok(SpawnState::Pending) | Err(_) => Err("the sandbox spawn was abandoned".into()),
        }
    }

    /// The sandbox calls run in, once it is up (started now, for a lazy executor).
    async fn running(&self) -> Result<Arc<Running>, String> {
        match &self.mode {
            Mode::Eager { state, sandbox } => {
                Self::settled(state).await?;
                sandbox
                    .lock()
                    .expect("sandbox lock")
                    .sandbox
                    .clone()
                    .ok_or_else(|| "the sandbox was destroyed".to_owned())
            }
            Mode::Lazy(lazy) => lazy.start().await.map(|(r, _)| r),
        }
    }

    async fn close_eager(&self, state: &watch::Receiver<SpawnState>, sandbox: &Shared) -> Closing {
        // A spawn still in flight is waited for, but not for ever: past the bound the slot
        // is marked closed and `fulfil` destroys the sandbox when it arrives.
        let settled = tokio::time::timeout(self.close_wait, Self::settled(state))
            .await
            .is_ok();
        let running = {
            let mut slot = sandbox.lock().expect("sandbox lock");
            slot.closed = true;
            slot.sandbox.take()
        };
        Closing { running, settled }
    }

    /// Wait (bounded) for a lazy spawn in flight, then take the running sandbox out: the
    /// executor is `Closed` after it when `close`, else `Cold`. A spawn still in flight past
    /// the bound is left to finish: closed, its task destroys what it gets
    /// ([`Lazy::settle`]); stopped idle, it runs on.
    async fn take_lazy(&self, lazy: &Lazy, close: bool) -> Closing {
        let starting = match &*lazy.life.lock().expect("life lock") {
            Life::Starting(rx) => Some(rx.clone()),
            _ => None,
        };
        let settled = match starting {
            Some(mut rx) => tokio::time::timeout(self.close_wait, rx.wait_for(Option::is_some))
                .await
                .is_ok(),
            None => true,
        };
        let mut life = lazy.life.lock().expect("life lock");
        let running = match &*life {
            Life::Closed => None,
            Life::Starting(_) if !close => None,
            _ => {
                let next = if close { Life::Closed } else { Life::Cold };
                match std::mem::replace(&mut *life, next) {
                    Life::Running(r, _) => Some(r),
                    _ => None,
                }
            }
        };
        Closing { running, settled }
    }

    /// Destroy what [`Self::close_eager`] or [`Self::take_lazy`] took, in bounded time.
    async fn destroy(&self, closing: Closing) -> Result<Option<String>, String> {
        let Some(running) = closing.running else {
            // An idle stop that finds a spawn in flight says so itself ([`IdleStop::Starting`]).
            return if closing.settled {
                Ok(None)
            } else {
                Err(format!(
                    "the sandbox was still starting after {:?}; it is destroyed as soon as \
                     the spawn returns",
                    self.close_wait
                ))
            };
        };
        let id = running.sb.id().to_string();
        // Destroying through the core handle works whoever else still holds the sandbox (a
        // tool task that is being dropped), and ends their calls. The destroy runs in its
        // own task, so giving up on it here does not stop it.
        let core = running.sb.core().clone();
        let destroy = tokio::spawn(async move {
            let res = core.destroy().await;
            drop(running);
            res
        });
        match tokio::time::timeout(self.close_wait, destroy).await {
            Ok(Ok(Ok(_))) => Ok(Some(id)),
            Ok(Ok(Err(e))) => Err(format!("destroying sandbox {id}: {e}")),
            Ok(Err(e)) => Err(format!("destroying sandbox {id}: {e}")),
            Err(_) => Err(format!(
                "destroying sandbox {id}: not finished after {:?} (still under way)",
                self.close_wait
            )),
        }
    }
}

/// What a close or an idle stop took out of the executor.
struct Closing {
    running: Option<Arc<Running>>,
    /// No spawn was left in flight.
    settled: bool,
}

impl Lazy {
    /// The running sandbox, started now if it is not (one spawn, however many wait).
    async fn start(self: &Arc<Self>) -> Result<(Arc<Running>, ExecutorInfo), String> {
        let mut rx = {
            let mut life = self.life.lock().expect("life lock");
            match &*life {
                Life::Running(r, info) => return Ok((r.clone(), info.clone())),
                Life::Closed => return Err(CLOSED.into()),
                Life::Starting(rx) => rx.clone(),
                Life::Cold => {
                    let (tx, rx) = watch::channel(None);
                    *life = Life::Starting(rx.clone());
                    // Its own task: a caller that stops waiting does not abandon the spawn
                    // the others wait for.
                    let me = self.clone();
                    tokio::spawn(async move {
                        let requested = Instant::now();
                        let spawned = me.spawner.spawn().await;
                        tx.send_replace(Some(me.settle(spawned, requested.elapsed())));
                    });
                    rx
                }
            }
        };
        let outcome = rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "the sandbox spawn was abandoned".to_owned())?
            .clone()
            .unwrap_or_else(|| Err("the sandbox spawn was abandoned".into()));
        outcome?;
        match &*self.life.lock().expect("life lock") {
            Life::Running(r, info) => Ok((r.clone(), info.clone())),
            Life::Closed => Err(CLOSED.into()),
            Life::Cold | Life::Starting(_) => Err("the sandbox was stopped".into()),
        }
    }

    /// Keep what the spawn gave, unless the executor was closed meanwhile: then dropping it
    /// destroys it in the background (as [`SandboxSlot::fulfil`] does). Only this spawn's
    /// task moves the life out of `Starting`, so `Starting` is this spawn.
    fn settle(
        &self,
        spawned: Result<Sandbox, String>,
        took: Duration,
    ) -> Result<ExecutorInfo, String> {
        let mut life = self.life.lock().expect("life lock");
        match spawned {
            Ok(sb) if matches!(*life, Life::Starting(_)) => {
                let info = info_of(&sb, took);
                *life = Life::Running(Running::new(sb), info.clone());
                Ok(info)
            }
            Ok(sb) => {
                drop(life);
                drop(sb);
                Err("the session closed while the sandbox was starting".into())
            }
            Err(m) => {
                if matches!(*life, Life::Starting(_)) {
                    *life = Life::Cold;
                }
                Err(m)
            }
        }
    }
}

impl SandboxSlot {
    /// Publish the outcome of the spawn: tool calls waiting for it go ahead (or fail).
    ///
    /// If the executor was closed in the meantime (it stopped waiting for this spawn), the
    /// sandbox is not kept: dropping it here destroys it in the background, and the owner
    /// of the `Sandcrab` waits for that in its `shutdown`. Call it inside a Tokio runtime.
    pub fn fulfil(self, spawned: Result<Sandbox, String>) {
        let state = match spawned {
            Ok(sb) => {
                let mut slot = self.sandbox.lock().expect("sandbox lock");
                if slot.closed {
                    drop(slot);
                    drop(sb);
                    SpawnState::Failed("the session closed while the sandbox was starting".into())
                } else {
                    let info = info_of(&sb, self.requested.elapsed());
                    slot.sandbox = Some(Running::new(sb));
                    SpawnState::Ready(info)
                }
            }
            Err(m) => SpawnState::Failed(m),
        };
        // `send_replace`: stores the value even if no receiver is left.
        self.state.send_replace(state);
    }
}

#[async_trait]
impl ToolExecutor for SandboxExecutor {
    async fn ready(&self) -> Result<ExecutorInfo, String> {
        match &self.mode {
            Mode::Eager { state, .. } => Self::settled(state).await,
            Mode::Lazy(lazy) => lazy.start().await.map(|(_, info)| info),
        }
    }

    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        let r = self.running().await.map_err(unavailable)?;
        if name == "bash" {
            return bash::run(&r.sb, &r.base_env, input, &cancel, self.cancel_grace).await;
        }
        // Not interruptible in the guest: the call runs to its end (see the module docs).
        r.sb.tool_dispatch(name, input).await
    }

    async fn close(&self) -> Result<Option<String>, String> {
        let closing = match &self.mode {
            Mode::Eager { state, sandbox } => self.close_eager(state, sandbox).await,
            // A spawn still in flight is waited for as in the eager case; past the bound
            // its task finds the executor closed and drops (destroys) the sandbox.
            Mode::Lazy(lazy) => self.take_lazy(lazy, true).await,
        };
        self.destroy(closing).await
    }

    fn is_lazy(&self) -> bool {
        matches!(self.mode, Mode::Lazy(_))
    }

    /// Lazy only; an eager executor cannot start again, so it keeps its sandbox. A spawn in
    /// flight is waited for (bounded) and its sandbox stopped; past the bound it is kept
    /// ([`IdleStop::Starting`]).
    async fn stop_idle(&self) -> Result<IdleStop, String> {
        let Mode::Lazy(lazy) = &self.mode else {
            return Ok(IdleStop::Nothing);
        };
        let closing = self.take_lazy(lazy, false).await;
        if closing.running.is_none() && !closing.settled {
            return Ok(IdleStop::Starting);
        }
        Ok(self
            .destroy(closing)
            .await?
            .map_or(IdleStop::Nothing, IdleStop::Stopped))
    }
}

pub mod fake {
    //! A scripted tool executor for tests: no sandbox, no I/O.

    use std::collections::{HashMap, HashSet};

    use serde_json::json;

    use super::*;

    type Handler = Box<dyn Fn(&Value) -> Result<Value, ToolError> + Send + Sync>;

    /// Answers `bash` with `{"exit_code": 0, "stdout": <command>}` and every other tool with
    /// an `unimplemented` error, unless a handler was registered for the tool. Records calls.
    pub struct FakeExecutor {
        info: ExecutorInfo,
        gate: watch::Sender<Option<Result<(), String>>>,
        handlers: HashMap<String, Handler>,
        delays: HashMap<String, Duration>,
        stoppable: HashSet<String>,
        stopped: Mutex<Vec<String>>,
        calls: Mutex<Vec<(String, Value)>>,
        closed: Mutex<bool>,
        /// Tools the host answers: their calls need no sandbox.
        host: HashSet<String>,
        /// Starts its "sandbox" at the first call, and can stop it ([`Self::lazy`]).
        lazy: bool,
        life: Mutex<FakeLife>,
        /// How long a lazy start takes once it has begun.
        start_delay: Duration,
    }

    /// A lazy fake's sandbox: the id of the one started and when it is up, and how many were
    /// started and stopped.
    #[derive(Debug, Default)]
    struct FakeLife {
        running: Option<(String, tokio::time::Instant)>,
        starts: usize,
        stops: usize,
    }

    impl std::fmt::Debug for FakeExecutor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeExecutor").finish_non_exhaustive()
        }
    }

    impl Default for FakeExecutor {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeExecutor {
        /// Ready at once.
        #[must_use]
        pub fn new() -> Self {
            let me = Self::not_ready();
            me.set_ready(Ok(()));
            me
        }

        /// Not ready until [`Self::set_ready`]: tool calls wait.
        #[must_use]
        pub fn not_ready() -> Self {
            Self {
                info: ExecutorInfo {
                    id: "fake-sandbox".into(),
                    template: "fake".into(),
                    backend: "fake".into(),
                    cwd: "/workspace".into(),
                    ports: Vec::new(),
                    spawn: Duration::ZERO,
                },
                gate: watch::channel(None).0,
                handlers: HashMap::new(),
                delays: HashMap::new(),
                stoppable: HashSet::new(),
                stopped: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
                closed: Mutex::new(false),
                host: HashSet::new(),
                lazy: false,
                life: Mutex::default(),
                start_delay: Duration::ZERO,
            }
        }

        /// Lazy ([`ToolExecutor::is_lazy`]): no "sandbox" until the first [`ToolExecutor::ready`]
        /// or call that needs one, and [`ToolExecutor::stop_idle`] stops it. The `n`th
        /// sandbox started is `fake-sandbox-<n>`. [`Self::set_ready`] with an error makes
        /// starts fail.
        #[must_use]
        pub fn lazy() -> Self {
            let mut me = Self::new();
            me.lazy = true;
            me
        }

        /// Calls of `tool` run on the host: they need no sandbox
        /// ([`ToolExecutor::needs_sandbox`]) and a lazy fake starts none for them.
        #[must_use]
        pub fn host_tool(mut self, tool: &str) -> Self {
            self.host.insert(tool.to_owned());
            self
        }

        /// A lazy start counts at once, and its sandbox is up `delay` later, whether anybody
        /// still waits for it or not (a real spawn runs in its own task). Stopped idle before
        /// that, it is kept, as a real one still starting is.
        #[must_use]
        pub fn slow_start(mut self, delay: Duration) -> Self {
            self.start_delay = delay;
            self
        }

        /// How many sandboxes a lazy fake started.
        #[must_use]
        pub fn starts(&self) -> usize {
            self.life.lock().expect("lock").starts
        }

        /// How many sandboxes a lazy fake stopped while idle.
        #[must_use]
        pub fn stops(&self) -> usize {
            self.life.lock().expect("lock").stops
        }

        /// The "spawn" finished (or failed).
        pub fn set_ready(&self, outcome: Result<(), String>) {
            self.gate.send_replace(Some(outcome));
        }

        /// Answer calls of `tool` with `f`.
        #[must_use]
        pub fn on(
            mut self,
            tool: &str,
            f: impl Fn(&Value) -> Result<Value, ToolError> + Send + Sync + 'static,
        ) -> Self {
            self.handlers.insert(tool.to_owned(), Box::new(f));
            self
        }

        /// Make every call of `tool` take `delay`.
        #[must_use]
        pub fn slow(mut self, tool: &str, delay: Duration) -> Self {
            self.delays.insert(tool.to_owned(), delay);
            self
        }

        /// A slow `tool` that honours its cancel token: it returns at once with a partial
        /// result marked `"cancelled": true`. Without this a slow call ignores the token.
        #[must_use]
        pub fn stoppable(mut self, tool: &str) -> Self {
            self.stoppable.insert(tool.to_owned());
            self
        }

        /// The tools whose calls were stopped by their cancel token, in order.
        #[must_use]
        pub fn stopped(&self) -> Vec<String> {
            self.stopped.lock().expect("lock").clone()
        }

        /// `(tool, input)` of every call dispatched, in arrival order.
        #[must_use]
        pub fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().expect("lock").clone()
        }

        #[must_use]
        pub fn is_closed(&self) -> bool {
            *self.closed.lock().expect("lock")
        }
    }

    #[async_trait]
    impl ToolExecutor for FakeExecutor {
        async fn ready(&self) -> Result<ExecutorInfo, String> {
            let mut rx = self.gate.subscribe();
            let outcome = rx
                .wait_for(Option::is_some)
                .await
                .map_err(|_| "fake executor dropped".to_owned())?
                .clone();
            outcome.unwrap_or_else(|| Err("unreachable".into()))?;
            if !self.lazy {
                return Ok(self.info.clone());
            }
            if self.is_closed() {
                return Err("the session is closed".into());
            }
            let (id, up_at) = {
                let mut life = self.life.lock().expect("lock");
                let life = &mut *life;
                let starts = &mut life.starts;
                life.running
                    .get_or_insert_with(|| {
                        *starts += 1;
                        (
                            format!("fake-sandbox-{starts}"),
                            tokio::time::Instant::now() + self.start_delay,
                        )
                    })
                    .clone()
            };
            if up_at > tokio::time::Instant::now() {
                tokio::time::sleep_until(up_at).await;
            }
            Ok(ExecutorInfo {
                id,
                ..self.info.clone()
            })
        }

        async fn dispatch(
            &self,
            name: &str,
            input: Value,
            cancel: CancelToken,
        ) -> Result<Value, ToolError> {
            if self.needs_sandbox(name) {
                self.ready().await.map_err(unavailable)?;
            }
            self.calls
                .lock()
                .expect("lock")
                .push((name.to_owned(), input.clone()));
            if let Some(d) = self.delays.get(name) {
                if self.stoppable.contains(name) {
                    tokio::select! {
                        () = tokio::time::sleep(*d) => {}
                        () = cancel.cancelled() => {
                            self.stopped.lock().expect("lock").push(name.to_owned());
                            return Ok(json!({
                                "exit_code": null,
                                "signal": 15,
                                "stdout": "partial",
                                "stderr": "",
                                "cancelled": true,
                            }));
                        }
                    }
                } else {
                    tokio::time::sleep(*d).await;
                }
            }
            if let Some(h) = self.handlers.get(name) {
                return h(&input);
            }
            Ok(match name {
                "bash" => json!({"exit_code": 0, "stdout": input["command"], "stderr": ""}),
                _ => json!({"error": {
                    "code": "unimplemented",
                    "message": format!("the fake executor has no `{name}`"),
                }}),
            })
        }

        async fn close(&self) -> Result<Option<String>, String> {
            *self.closed.lock().expect("lock") = true;
            if self.lazy {
                return Ok(self
                    .life
                    .lock()
                    .expect("lock")
                    .running
                    .take()
                    .map(|(id, _)| id));
            }
            Ok(Some(self.info.id.clone()))
        }

        fn is_lazy(&self) -> bool {
            self.lazy
        }

        fn needs_sandbox(&self, name: &str) -> bool {
            !self.host.contains(name)
        }

        async fn stop_idle(&self) -> Result<IdleStop, String> {
            if !self.lazy {
                return Ok(IdleStop::Nothing);
            }
            let mut life = self.life.lock().expect("lock");
            match life.running.take() {
                None => Ok(IdleStop::Nothing),
                Some(starting @ (_, up_at)) if up_at > tokio::time::Instant::now() => {
                    life.running = Some(starting);
                    Ok(IdleStop::Starting)
                }
                Some((id, _)) => {
                    life.stops += 1;
                    Ok(IdleStop::Stopped(id))
                }
            }
        }
    }
}
