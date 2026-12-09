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

/// The sandbox, and whether the executor was closed (a sandbox that arrives after that is
/// destroyed at once).
#[derive(Default)]
struct Slot {
    sandbox: Option<Arc<Sandbox>>,
    closed: bool,
}

type Shared = Arc<Mutex<Slot>>;

/// A sandbox that may still be spawning. Tools wait for it; nothing else does.
pub struct SandboxExecutor {
    state: watch::Receiver<SpawnState>,
    sandbox: Shared,
    /// What `bash` starts from: the environment of `crabd`, asked for once.
    base_env: BaseEnv,
    /// Grace between `SIGTERM` and `SIGKILL` for a cancelled `bash`.
    pub cancel_grace: Duration,
    /// Bound on waiting for a spawn in flight at [`ToolExecutor::close`], and on the destroy.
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
        f.debug_struct("SandboxExecutor")
            .field("state", &*self.state.borrow())
            .finish_non_exhaustive()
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
            Self {
                state: rx,
                sandbox,
                base_env: BaseEnv::default(),
                cancel_grace: DEFAULT_CANCEL_GRACE,
                close_wait: DEFAULT_CLOSE_WAIT,
            },
        )
    }

    /// An executor on a sandbox that is already up.
    #[must_use]
    pub fn ready(sandbox: Sandbox) -> Self {
        let (slot, me) = Self::pending();
        slot.fulfil(Ok(sandbox));
        me
    }

    /// The outcome of the spawn; a slot dropped without one counts as a failure.
    async fn settled(&self) -> Result<ExecutorInfo, String> {
        let mut rx = self.state.clone();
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

    fn current(&self) -> Option<Arc<Sandbox>> {
        self.sandbox.lock().expect("sandbox lock").sandbox.clone()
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
                    slot.sandbox = Some(Arc::new(sb));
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
        self.settled().await
    }

    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        self.settled().await.map_err(unavailable)?;
        let Some(sb) = self.current() else {
            return Err(unavailable("the sandbox was destroyed"));
        };
        if name == "bash" {
            return bash::run(&sb, &self.base_env, input, &cancel, self.cancel_grace).await;
        }
        // Not interruptible in the guest: the call runs to its end (see the module docs).
        sb.tool_dispatch(name, input).await
    }

    async fn close(&self) -> Result<Option<String>, String> {
        // A spawn still in flight is waited for, but not for ever: past the bound the slot
        // is marked closed and `fulfil` destroys the sandbox when it arrives.
        let settled = tokio::time::timeout(self.close_wait, self.settled()).await;
        let sb = {
            let mut slot = self.sandbox.lock().expect("sandbox lock");
            slot.closed = true;
            slot.sandbox.take()
        };
        let Some(sb) = sb else {
            return match settled {
                Ok(_) => Ok(None),
                Err(_) => Err(format!(
                    "the sandbox was still starting after {:?}; it is destroyed as soon as \
                     the spawn returns",
                    self.close_wait
                )),
            };
        };
        let id = sb.id().to_string();
        // Destroying through the core handle works whoever else still holds the sandbox (a
        // tool task that is being dropped), and ends their calls. The destroy runs in its
        // own task, so giving up on it here does not stop it.
        let core = sb.core().clone();
        let destroy = tokio::spawn(async move {
            let res = core.destroy().await;
            drop(sb);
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
            }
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
            outcome
                .unwrap_or_else(|| Err("unreachable".into()))
                .map(|()| self.info.clone())
        }

        async fn dispatch(
            &self,
            name: &str,
            input: Value,
            cancel: CancelToken,
        ) -> Result<Value, ToolError> {
            self.ready().await.map_err(unavailable)?;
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
            Ok(Some(self.info.id.clone()))
        }
    }
}
