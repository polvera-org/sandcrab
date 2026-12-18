//! The ACP agent: requests in, answers and `session/update`s out, one engine per session.
//!
//! Transport and surroundings are parameters: [`serve`] reads lines from any reader and
//! writes them to any writer, and everything it needs from the machine (a model client, a
//! place to run tools, the session store's directory) comes from a [`Host`]. The binary
//! serves stdin / stdout on a sandbox host; tests serve an in-memory pipe on a scripted one.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sandcrab_sdk::ToolDefinition;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;

use super::conn::Conn;
use super::llm::SwitchLlm;
use super::map::{self, Mapper, McpNames, Mode};
use super::permission::{Gate, ModeCell, PermissionExecutor};
use super::prefix::{Prefix, prompt_context, session_setup};
use super::rpc::{self, Incoming, RpcError};
use crate::cost::UsageTotals;
use crate::engine::{
    self, EngineConfig, EngineHandle, EventKind, Events, SessionStorage, ToolExecutor,
};
use crate::instructions;
use crate::llm::LlmClient;
use crate::mcp::{self, HttpServer, McpTools, RoutedExecutor};
use crate::ports::skills::{FileSkillSource, SkillCatalog, SkillScope, SkillSource as _};
use crate::ports::store::{FileSessionStore, SessionStore};
use crate::session::{RESUME_NOTE, check_resumed_provider};
use crate::skills::{self, Layout, SkillRoot};
use crate::store::{self, MountSource, MountSpec, Record, SessionHeader, SessionSpec, StoreError};

/// The ACP protocol version this agent speaks.
pub const PROTOCOL_VERSION: u64 = 1;
/// Longest line read. A longer one is answered with a parse error and skipped.
pub const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
/// How long a closing session may take to destroy its sandbox before the process moves on.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long closing every session may take when the connection ends, all of them together.
/// Shorter than the process's exit bound ([`crate::session::TERMINATE_BOUND`]), so that
/// what follows (the last messages, the host's own cleanup) still fits.
pub const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);
/// How long the client has to read the last messages once everything is closed.
pub const WRITER_DRAIN_BOUND: Duration = Duration::from_secs(2);
/// Most lines held for a session that is still being loaded.
const HELD_MAX: usize = 256;

/// One directory of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirSpec {
    /// Canonical host path; the same path inside the sandbox.
    pub path: PathBuf,
    pub read_only: bool,
}

/// The directories a session works in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDirs {
    /// The working directory (canonical). Always read-write.
    pub cwd: PathBuf,
    /// Every directory of the session, the working directory first.
    pub all: Vec<DirSpec>,
    /// The directories to mount: `all` without those that lie inside another one.
    pub mounts: Vec<DirSpec>,
}

/// Work out a session's directories from `cwd`, `additionalDirectories` and the paths
/// marked read-only. Every path must be absolute and an existing directory; they are made
/// canonical (mounts are symlink-free). A directory inside another one of the session is
/// covered by that mount, which is only right when both have the same mode: mounts cannot
/// nest, so a read-only directory inside a read-write one (or the reverse) is refused
/// rather than quietly given the outer mode.
pub fn plan_dirs(
    cwd: &str,
    additional: &[String],
    read_only: &[String],
) -> Result<SessionDirs, RpcError> {
    let canonical = |what: &str, p: &str| -> Result<PathBuf, RpcError> {
        if !Path::new(p).is_absolute() {
            return Err(RpcError::invalid_params(format!(
                "{what} `{p}` must be an absolute path"
            )));
        }
        match std::fs::canonicalize(p) {
            Ok(c) if c.is_dir() => Ok(c),
            Ok(_) => Err(RpcError::invalid_params(format!(
                "{what} `{p}` is not a directory"
            ))),
            Err(e) => Err(RpcError::invalid_params(format!("{what} `{p}`: {e}"))),
        }
    };
    let cwd = canonical("cwd", cwd)?;
    let mut ro: Vec<PathBuf> = Vec::new();
    for p in read_only {
        ro.push(canonical("read-only directory", p)?);
    }
    let mut all = vec![DirSpec {
        path: cwd.clone(),
        read_only: false,
    }];
    for p in additional {
        let path = canonical("additional directory", p)?;
        if all.iter().any(|d| d.path == path) {
            continue;
        }
        let read_only = ro.contains(&path);
        all.push(DirSpec { path, read_only });
    }
    for p in &ro {
        if *p == cwd {
            return Err(RpcError::invalid_params(format!(
                "the working directory `{}` cannot be read-only",
                cwd.display()
            )));
        }
        if !all.iter().any(|d| d.path == *p) {
            return Err(RpcError::invalid_params(format!(
                "read-only directory `{}` is not one of the session's additional directories",
                p.display()
            )));
        }
    }
    let mut mounts = Vec::new();
    for d in &all {
        let outer = all
            .iter()
            .find(|o| o.path != d.path && d.path.starts_with(&o.path));
        match outer {
            None => mounts.push(d.clone()),
            Some(o) if o.read_only == d.read_only => {}
            Some(o) => {
                let mode = |ro: bool| if ro { "read-only" } else { "read-write" };
                return Err(RpcError::invalid_params(format!(
                    "`{}` ({}) lies inside `{}` ({}): directories of one session cannot nest \
                     with different modes",
                    d.path.display(),
                    mode(d.read_only),
                    o.path.display(),
                    mode(o.read_only)
                )));
            }
        }
    }
    Ok(SessionDirs { cwd, all, mounts })
}

/// A place to run a session's tools, once [`Host::open`] set it up.
pub struct Opened {
    pub exec: Arc<dyn ToolExecutor>,
    pub template: String,
    pub backend: String,
    /// The network policy, as the system prompt words it.
    pub network: String,
    /// The tools of `exec`.
    pub tools: Vec<ToolDefinition>,
    /// `exec` runs tools in this process (`--host-sandbox`), not in a sandbox: the system
    /// prompt says so.
    pub host_sandbox: bool,
}

/// What the agent needs from the machine it runs on.
#[async_trait]
pub trait Host: Send + Sync + 'static {
    /// The model a new session starts with.
    fn default_model(&self) -> String;

    /// Models to offer as values of the `model` option.
    fn models(&self) -> Vec<String>;

    /// A client for `model` of session `session`. Fails with "authentication required" when
    /// there is nothing to sign in with.
    fn llm(&self, session: &str, model: &str) -> Result<Arc<dyn LlmClient>, RpcError>;

    /// Where session journals live. `None`: sessions are not saved and cannot be resumed.
    fn sessions_dir(&self) -> Option<PathBuf>;

    /// Check the session's directories and start the place its tools run in. May return
    /// before that place is up: the executor makes the first tool call wait.
    async fn open(&self, session: &str, dirs: &SessionDirs) -> Result<Opened, RpcError>;

    /// The session is over and its engine has closed its executor.
    async fn release(&self, session: &str);

    /// The Rust adapters this host injects for the optional extensions (memory,
    /// knowledge). None by default: an extension is then disabled, or host-owned when
    /// the host claims it in `hostOwned`.
    fn extensions(&self) -> crate::ports::ExtensionPlugins {
        crate::ports::ExtensionPlugins::default()
    }
}

/// Settings of the agent that do not depend on the host.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub startup: crate::host_mode::HostOwned,
    pub sessions_dir_explicit: bool,
    pub compact_at_explicit: bool,
    /// The mode a session starts in.
    pub default_mode: Mode,
    /// How long the client has to answer a permission request.
    pub permission_timeout: Duration,
    /// Model calls per prompt turn.
    pub max_turns: u32,
    /// The context window and what one prompt may spend, for every session.
    pub limits: engine::Limits,
    /// How long connecting to a session's MCP servers may take (they are connected at the
    /// same time): the longest `session/new` waits for them.
    pub mcp_connect_timeout: Duration,
    /// How long one call of an MCP tool may take.
    pub mcp_call_timeout: Duration,
    pub process_start: Option<Instant>,
    /// Notified (one permit) when the read loop has ended and the sessions are being
    /// closed, whatever ended it: the caller's exit bound starts there.
    pub ending: Option<Arc<Notify>>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            default_mode: Mode::Ask,
            permission_timeout: Duration::from_secs(600),
            max_turns: 100,
            startup: crate::host_mode::HostOwned::NONE,
            sessions_dir_explicit: false,
            compact_at_explicit: false,
            limits: engine::Limits::default(),
            mcp_connect_timeout: mcp::CONNECT_TIMEOUT,
            mcp_call_timeout: mcp::CALL_TIMEOUT,
            process_start: None,
            ending: None,
        }
    }
}

/// Why [`serve`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeEnd {
    /// The client closed its side.
    Eof,
    /// The shutdown future resolved (a signal).
    Shutdown,
}

#[derive(Default)]
struct TurnState {
    /// The id of the `session/prompt` being answered.
    active: Option<Value>,
    /// Set once the session cannot run tools any more.
    broken: Option<String>,
    /// The active prompt is a `/compact`: the engine's `Compacted` or `Error` answers it.
    compacting: bool,
}

struct Session {
    id: String,
    engine: EngineHandle,
    mode: ModeCell,
    llm: Arc<SwitchLlm>,
    turn: Mutex<TurnState>,
    /// Set when compactions are `compaction_update`s: the mapper's twin, to start a manual one.
    compactions: Option<map::CompactionUpdates>,
    /// `true` once the engine has closed (its sandbox is destroyed).
    closed: watch::Receiver<bool>,
}

impl Session {
    fn model(&self) -> String {
        self.llm.model().to_owned()
    }

    async fn wait_closed(&self) {
        let mut rx = self.closed.clone();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, rx.wait_for(|c| *c)).await;
    }
}

/// Put `ev` at the end of `backlog`. A text or thinking delta that follows one of the same
/// kind becomes part of it: while the client does not read, what waits here grows by the
/// model's text, not by one queued message per token.
fn push_coalesced(backlog: &mut VecDeque<EventKind>, ev: EventKind) {
    match (backlog.back_mut(), ev) {
        (Some(EventKind::TextDelta { text: held }), EventKind::TextDelta { text })
        | (Some(EventKind::ThinkingDelta { text: held }), EventKind::ThinkingDelta { text }) => {
            held.push_str(&text);
        }
        (_, ev) => backlog.push_back(ev),
    }
}

/// Reads the engine's events for one session: updates out, the prompt's answer at the end
/// of each turn.
///
/// Events are taken from the engine as they come and passed on only while the outgoing
/// queue has room ([`Conn::ready`]): a client that stops reading stdout slows this session
/// down to its pace instead of growing the queue. What waits meanwhile is held here,
/// deltas merged ([`push_coalesced`]), in order.
async fn pump(
    session: Arc<Session>,
    mut events: Events,
    conn: Conn,
    gate: Arc<Gate>,
    mut mapper: Mapper,
    closed: watch::Sender<bool>,
) {
    let mut backlog: VecDeque<EventKind> = VecDeque::new();
    let mut ended = false;
    loop {
        let kind = tokio::select! {
            biased;
            () = conn.ready(), if !backlog.is_empty() => backlog.pop_front().expect("not empty"),
            ev = events.recv(), if !ended => {
                match ev {
                    Some(ev) => push_coalesced(&mut backlog, ev.kind),
                    None => ended = true,
                }
                continue;
            }
            else => break,
        };
        for u in mapper.updates(&kind, &|tool| gate.asks(tool)) {
            conn.update(&session.id, u);
        }
        // A `/compact` has no turn: the engine's answer to `Op::Compact` ends the prompt.
        let compact_end = map::compact_end(&kind).map(|end| match (end, &kind) {
            (map::CompactEnd::Compacted, _) => (None, "end_turn"),
            (map::CompactEnd::Cancelled, _) => (None, "cancelled"),
            (_, EventKind::Error { message }) => (Some(message.clone()), "end_turn"),
            (_, _) => (None, "end_turn"),
        });
        if let Some((note, stop)) = compact_end {
            let id = {
                let mut t = session.turn.lock().expect("lock");
                if t.compacting {
                    t.compacting = false;
                    t.active.take()
                } else {
                    None
                }
            };
            if let Some(id) = id {
                if let Some(m) = note {
                    conn.update(&session.id, map::compact_note(&m));
                }
                conn.respond(&id, Ok(json!({"stopReason": stop})));
            }
        }
        match kind {
            // Only now may the call ask for permission: the client knows about it.
            EventKind::ToolCallStarted { id, .. } => gate.announced().insert(&id),
            EventKind::ToolCallFinished { outcome, .. } => gate.announced().remove(&outcome.id),
            EventKind::SandboxFailed { message } => {
                tracing::error!(session = %session.id, "the sandbox did not start: {message}");
                let running = {
                    let mut t = session.turn.lock().expect("lock");
                    t.broken = Some(message);
                    t.active.is_some()
                };
                if running {
                    // No sandbox, no session: stop the model request that is under way.
                    let _ = session.engine.cancel();
                }
            }
            EventKind::Error { message } => {
                tracing::warn!(session = %session.id, "{message}");
            }
            EventKind::Retry {
                attempt, reason, ..
            } => {
                tracing::warn!(session = %session.id, attempt, "model request retried: {reason}");
            }
            EventKind::TurnFinished {
                outcome,
                usage,
                failure,
                ..
            } => {
                for u in mapper.close_open() {
                    if let Some(id) = u["toolCallId"].as_str() {
                        gate.announced().remove(id);
                    }
                    conn.update(&session.id, u);
                }
                let (active, broken) = {
                    let mut t = session.turn.lock().expect("lock");
                    (t.active.take(), t.broken.clone())
                };
                if let Some(id) = active {
                    let result = match broken {
                        Some(m) => Err(sandbox_error(&m)),
                        None => map::prompt_result(&outcome, &usage, failure),
                    };
                    conn.respond(&id, result);
                }
            }
            EventKind::Closed { destroy_error, .. } => {
                if let Some(e) = destroy_error {
                    tracing::warn!(session = %session.id, "{e}");
                }
                break;
            }
            _ => {}
        }
    }
    // The engine is gone: a prompt still waiting gets an answer, not silence.
    let active = session.turn.lock().expect("lock").active.take();
    if let Some(id) = active {
        conn.respond(&id, Err(RpcError::internal("the session ended")));
    }
    closed.send_replace(true);
}

fn sandbox_error(message: &str) -> RpcError {
    RpcError::internal(format!("the sandbox did not start: {message}"))
        .with_data(json!({"kind": "sandbox_unavailable"}))
}

fn store_error(e: &StoreError) -> RpcError {
    match e {
        StoreError::NotFound(_) => RpcError::not_found(e.to_string()),
        StoreError::BadId(_) => RpcError::invalid_params(e.to_string()),
        _ => RpcError::internal(e.to_string()),
    }
}

/// How a session is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    New,
    /// Continue a stored session and replay it to the client.
    Load,
    /// Continue a stored session without replaying it.
    Resume,
}

fn strings(v: &Value, what: &str) -> Result<Vec<String>, RpcError> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                x.as_str().map(str::to_owned).ok_or_else(|| {
                    RpcError::invalid_params(format!("`{what}` must be a list of strings"))
                })
            })
            .collect(),
        _ => Err(RpcError::invalid_params(format!(
            "`{what}` must be a list of strings"
        ))),
    }
}

/// The text of a `systemPrompt` in `append` mode (the only one offered); `None` when absent.
fn appended_system_prompt(v: &Value) -> Result<Option<String>, RpcError> {
    if v.is_null() {
        return Ok(None);
    }
    match v["mode"].as_str() {
        None | Some("append") => {}
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "systemPrompt mode `{other}` is not supported (only `append`)"
            )));
        }
    }
    let mut parts = Vec::new();
    for b in v["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match (b["type"].as_str(), b["text"].as_str()) {
            (Some("text"), Some(t)) => parts.push(t),
            _ => {
                return Err(RpcError::invalid_params(
                    "systemPrompt content must be text blocks",
                ));
            }
        }
    }
    let text = parts.join("\n\n");
    Ok((!text.trim().is_empty()).then_some(text))
}

/// The open sessions of the connection.
#[derive(Default)]
struct Sessions {
    open: HashMap<String, Arc<Session>>,
    /// The connection is ending: a session that finishes opening now is closed at once.
    ending: bool,
}

/// What the read loop and the tasks that open and close sessions share.
struct Shared {
    effective: std::sync::OnceLock<crate::host_mode::HostOwned>,
    /// The client shows ACP `compaction_update`s (`clientCapabilities.session.compaction`)
    /// and the agent owns compaction: set once by `initialize`, for every session of the
    /// connection.
    compaction_updates: std::sync::OnceLock<bool>,
    conn: Conn,
    host: Arc<dyn Host>,
    opts: ServerOptions,
    sessions: Mutex<Sessions>,
}

fn blocking_failed(e: &tokio::task::JoinError) -> RpcError {
    RpcError::internal(format!("an internal task failed: {e}"))
}

impl Shared {
    fn session(&self, params: &Value) -> Result<Arc<Session>, RpcError> {
        let Some(id) = params["sessionId"].as_str() else {
            return Err(RpcError::invalid_params("`sessionId` is missing"));
        };
        self.sessions
            .lock()
            .expect("lock")
            .open
            .get(id)
            .cloned()
            .ok_or_else(|| RpcError::not_found(format!("no open session `{id}`")))
    }

    fn state_of(&self, s: &Session) -> Value {
        json!({
            "modes": map::mode_state(s.mode.get()),
            "configOptions": map::config_options(s.mode.get(), &s.model(), &self.host.models()),
        })
    }

    /// Open a session. Runs as a task of its own ([`Server::start_open`]): connecting MCP
    /// servers, reading a journal and waiting for the host can take long, and the
    /// connection goes on reading meanwhile.
    ///
    /// The task is dropped when the connection ends. Nothing it has started outlives that:
    /// MCP sessions are per request, a journal lock goes with its file, and whatever the
    /// host has opened is closed by the host's own shutdown.
    async fn open(self: Arc<Self>, how: Open, params: Value) -> Result<Value, RpcError> {
        let Some(cwd) = params["cwd"].as_str() else {
            return Err(RpcError::invalid_params("`cwd` is missing"));
        };
        let additional = strings(&params["additionalDirectories"], "additionalDirectories")?;
        let meta = &params["_meta"]["sandcrab"];
        let read_only = strings(
            &meta["readOnlyDirectories"],
            "_meta.sandcrab.readOnlyDirectories",
        )?;
        let appended = appended_system_prompt(&params["systemPrompt"])?;
        let mut servers = Vec::new();
        for s in params["mcpServers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            servers.push(HttpServer::from_acp(s).map_err(RpcError::invalid_params)?);
        }
        let stored_id = match how {
            Open::New => None,
            Open::Load | Open::Resume => match params["sessionId"].as_str() {
                Some(id) => Some(id.to_owned()),
                None => return Err(RpcError::invalid_params("`sessionId` is missing")),
            },
        };

        // File system work, off the runtime: the directories, the stored session (a journal
        // can hold megabytes of images) and the project's instruction files.
        // The stored session first: a wrong id must not cost a sandbox.
        let owned = *self.effective.get().expect("initialized");
        let sessions_dir = self.host.sessions_dir().filter(|_| !owned.sessions);
        let (cwd, dir) = (cwd.to_owned(), sessions_dir.clone());
        let files = tokio::task::spawn_blocking(move || {
            let dirs = plan_dirs(&cwd, &additional, &read_only)?;
            let loaded = match stored_id {
                None => None,
                Some(id) => {
                    let Some(dir) = &dir else {
                        return Err(RpcError::not_found("sessions are not saved on this host"));
                    };
                    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.clone()));
                    // Locked, then read: nothing another process wrote is cut off.
                    Some(SessionStorage::resume_locked(store, &id).map_err(|e| store_error(&e))?)
                }
            };
            let roots: Vec<(PathBuf, String)> = dirs
                .all
                .iter()
                .map(|d| (d.path.clone(), d.path.display().to_string()))
                .collect();
            let found = instructions::load(&roots);
            // Only the directories this session names, never `$HOME` or the state root: a
            // host that stages a skill root gets that root and the project, nothing else.
            let catalog = if owned.skills {
                // Host-owned: no discovery, and nothing is staged.
                SkillCatalog::default()
            } else {
                let scope = SkillScope::new(
                    dirs.all
                        .iter()
                        .map(|d| SkillRoot {
                            host: d.path.clone(),
                            guest: d.path.display().to_string(),
                            layout: Layout::DotAgents,
                        })
                        .collect(),
                );
                FileSkillSource.discover(&scope)
            };
            Ok((dirs, loaded, found, catalog))
        })
        .await
        .map_err(|e| blocking_failed(&e))?;
        let (dirs, loaded, found, skill_catalog) = files?;
        let skills = skill_catalog.index();

        let id = match &loaded {
            Some((l, _)) => l.header.id.clone(),
            None => store::new_session_id(),
        };
        let model = match &loaded {
            Some((l, _)) if map::valid_model_id(&l.model) => l.model.clone(),
            _ => self.host.default_model(),
        };
        // No key, no session: the client hears "authentication required" here, not later.
        let llm = Arc::new(SwitchLlm::new(self.host.llm(&id, &model)?));
        // A history is not portable between providers: a stored session stays on its own.
        let provider = llm.provider();
        if let Some((l, _)) = &loaded {
            match check_resumed_provider(&id, &l.header, &provider) {
                Ok(None) => {}
                Ok(Some(warning)) => tracing::warn!(session = %id, "{warning}"),
                Err(e) => {
                    return Err(RpcError::invalid_params(e.to_string())
                        .with_data(json!({"kind": "provider_mismatch"})));
                }
            }
        }

        let mcp = McpTools::connect(&servers, self.opts.mcp_connect_timeout)
            .await
            .map_err(|e| {
                RpcError::internal(e.to_string())
                    .with_data(json!({"kind": "mcp_unavailable", "server": e.server()}))
            })?
            .with_call_timeout(self.opts.mcp_call_timeout);
        let opened = match self.host.open(&id, &dirs).await {
            Ok(o) => o,
            Err(e) => {
                // No session: the MCP servers are told so.
                tokio::spawn(async move { mcp.close().await });
                return Err(e);
            }
        };
        let origins = mcp.origins();
        let cwd = dirs.cwd.display().to_string();
        let (Prefix { system, tools }, catalog) = session_setup(
            prompt_context(&opened.template, &opened.network, owned, &dirs),
            &opened.tools,
            mcp.definitions(),
            &origins,
            mcp.server_names(),
            appended.as_deref(),
        );
        let mcp_names = McpNames::new(origins);
        let spec = SessionSpec {
            dir: dirs.cwd.clone(),
            template: opened.template.clone(),
            backend: opened.backend.clone(),
            network: None,
            cwd: Some(cwd.clone()),
            ports: Vec::new(),
            mounts: dirs
                .mounts
                .iter()
                .map(|d| MountSpec {
                    source: MountSource::Host {
                        host: d.path.clone(),
                    },
                    guest: d.path.clone(),
                    read_only: d.read_only,
                })
                .collect(),
        };
        for s in &found.skipped {
            tracing::warn!(session = %id, "project instructions not loaded: {s}");
        }
        for s in &skill_catalog.diagnostics {
            tracing::warn!(session = %id, "skill not loaded: {s}");
        }

        let mode = ModeCell::new(self.opts.default_mode);
        let gate = Arc::new(
            Gate::new(
                self.conn.clone(),
                id.clone(),
                cwd.clone(),
                mode.clone(),
                self.opts.permission_timeout,
            )
            .with_mcp_names(mcp_names.clone()),
        );
        let routed: Arc<dyn ToolExecutor> = if mcp.is_empty() {
            opened.exec
        } else {
            Arc::new(RoutedExecutor::new(opened.exec, Arc::new(mcp)))
        };
        let exec = Arc::new(PermissionExecutor::new(routed, gate.clone()));

        let mut cfg = EngineConfig::new(llm.clone(), exec, system.clone(), tools);
        cfg.deferred = Some(Arc::new(catalog));
        cfg.session_id.clone_from(&id);
        cfg.max_turns = self.opts.max_turns.max(1);
        cfg.context = self.opts.limits.context.clone();
        cfg.context.compaction_disabled = owned.compaction;
        cfg.budget = self.opts.limits.budget.clone();
        cfg.preamble = found.render().into_iter().chain(skills.render()).collect();
        cfg.process_start = self.opts.process_start;
        let mut prior = UsageTotals::default();
        let mut history: Vec<Value> = Vec::new();
        match loaded {
            Some((mut l, mut storage)) => {
                if let Err(e) =
                    crate::session::move_codex_session(&mut l, storage.journal_mut(), &provider)
                {
                    tracing::warn!(session = %id, "{e}");
                }
                if l.spec != spec {
                    let record = Record::Spec {
                        ts: store::now_ts(),
                        spec,
                    };
                    if let Err(e) = storage.journal_mut().append(&record) {
                        tracing::warn!(session = %id, "{e}");
                    }
                }
                prior = l.totals.clone();
                if how == Open::Load {
                    history.clone_from(&l.messages);
                }
                cfg.history = l.messages;
                cfg.usage = l.totals;
                cfg.turns = l.turns;
                // The skills may have changed since the session was saved. The index it
                // holds stays as it is (the cached history does not move); a change comes
                // as a note with the next prompt.
                cfg.prompt_notes = std::iter::once(RESUME_NOTE.to_owned())
                    .chain(
                        (!owned.skills)
                            .then(|| skills.update_since(&cfg.history))
                            .flatten(),
                    )
                    .collect();
                cfg.store = Some(storage);
            }
            None => {
                if let Some(dir) = &sessions_dir {
                    let header = SessionHeader::new(&id, &model, &system, spec)
                        .with_provider(&provider.name, &provider.base_url);
                    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.clone()));
                    cfg.store =
                        Some(SessionStorage::create(store, header).map_err(|e| store_error(&e))?);
                }
            }
        }
        // A load replays the conversation before it answers, at the pace the client reads.
        let skip = |t: &str| {
            t == RESUME_NOTE || t.starts_with("<project_instructions>") || skills::is_block(t)
        };
        for u in map::replay(&history, &cwd, &mcp_names, &skip) {
            self.conn.ready().await;
            self.conn.update(&id, u);
        }
        drop(history);

        // From here to the session being in the table nothing waits: a task dropped in
        // between (the connection ends) would leave an engine nobody closes.
        let (engine, events) = engine::start(cfg);
        let (closed_tx, closed_rx) = watch::channel(false);
        let compactions = self
            .compaction_updates
            .get()
            .copied()
            .unwrap_or(false)
            .then(map::CompactionUpdates::default);
        let session = Arc::new(Session {
            id: id.clone(),
            engine,
            mode,
            llm,
            turn: Mutex::default(),
            compactions: compactions.clone(),
            closed: closed_rx,
        });
        let mut mapper = Mapper::new(cwd.clone(), prior).with_mcp_names(mcp_names.clone());
        if let Some(c) = compactions {
            mapper = mapper.with_compaction_updates(c);
        }
        tokio::spawn(pump(
            session.clone(),
            events,
            self.conn.clone(),
            gate,
            mapper,
            closed_tx,
        ));
        let mut state = self.state_of(&session);
        if how == Open::New {
            state["sessionId"] = json!(id);
        }
        let ending = {
            let mut sessions = self.sessions.lock().expect("lock");
            if !sessions.ending {
                sessions.open.insert(id.clone(), session.clone());
            }
            sessions.ending
        };
        if ending {
            let _ = session.engine.close();
            let me = self.clone();
            tokio::spawn(async move {
                session.wait_closed().await;
                me.host.release(&session.id).await;
            });
            return Err(RpcError::internal("the agent is shutting down"));
        }
        Ok(state)
    }

    fn set_mode(&self, session: &Session, id: &str) -> Result<(), RpcError> {
        let Some(mode) = Mode::parse(id) else {
            return Err(RpcError::invalid_params(format!(
                "unknown mode `{id}` (available: ask, auto)"
            )));
        };
        session.mode.set(mode);
        // Reported every time, also when the mode did not change: a client that checks the
        // mode it set waits for this.
        self.conn.update(
            &session.id,
            json!({"sessionUpdate": "current_mode_update", "currentModeId": mode.id()}),
        );
        Ok(())
    }

    fn set_config_option(&self, params: &Value) -> Result<Value, RpcError> {
        let session = self.session(params)?;
        let Some(option) = params["configId"].as_str() else {
            return Err(RpcError::invalid_params("`configId` is missing"));
        };
        let Some(value) = params["value"].as_str() else {
            return Err(RpcError::invalid_params("`value` must be a string"));
        };
        match option {
            "mode" => self.set_mode(&session, value)?,
            "model" => {
                if !map::valid_model_id(value) {
                    return Err(RpcError::invalid_params(format!(
                        "`{value}` is not a model id"
                    )));
                }
                if value != session.model() {
                    session.llm.switch(self.host.llm(&session.id, value)?);
                }
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unknown config option `{other}` (available: mode, model)"
                )));
            }
        }
        Ok(json!({
            "configOptions": map::config_options(
                session.mode.get(),
                &session.model(),
                &self.host.models(),
            ),
        }))
    }

    /// Start a turn. Its answer is sent when the turn ends, by the session's pump.
    fn prompt(&self, id: &Value, params: &Value) -> Result<(), RpcError> {
        let session = self.session(params)?;
        let text = map::prompt_text(&params["prompt"])?;
        let compact = map::is_compact_command(&text);
        if compact && self.effective.get().is_some_and(|o| o.compaction) {
            return Err(RpcError::invalid_request("compaction is owned by the host")
                .with_data(json!({"kind": "host_owned"})));
        }
        {
            let mut t = session.turn.lock().expect("lock");
            if let Some(m) = &t.broken {
                return Err(sandbox_error(m));
            }
            if t.active.is_some() {
                return Err(RpcError::invalid_request(
                    "a prompt is already running in this session; cancel it first",
                ));
            }
            t.active = Some(id.clone());
            t.compacting = compact;
        }
        let sent = if compact {
            if let Some(c) = &session.compactions {
                self.conn.update(&session.id, c.start());
            }
            session.engine.compact()
        } else {
            session.engine.prompt(text)
        };
        if sent.is_err() {
            {
                let mut t = session.turn.lock().expect("lock");
                t.active = None;
                t.compacting = false;
            }
            return Err(RpcError::internal("the session has ended"));
        }
        Ok(())
    }

    fn cancel(&self, params: &Value) {
        if let Ok(session) = self.session(params) {
            // The turn ends as interrupted and its prompt is answered `cancelled`. Tool
            // calls waiting for a permission answer are dropped with it.
            let _ = session.engine.cancel();
        }
    }

    /// `$/cancel_request`: only a running prompt can be cancelled.
    fn cancel_request(&self, params: &Value) {
        let wanted = &params["requestId"];
        let all: Vec<Arc<Session>> = {
            let sessions = self.sessions.lock().expect("lock");
            sessions.open.values().cloned().collect()
        };
        for s in all {
            let hit = s.turn.lock().expect("lock").active.as_ref() == Some(wanted);
            if hit {
                let _ = s.engine.cancel();
            }
        }
    }
}

/// The read loop's side of the connection.
///
/// Requests are answered in the order they arrive, with two exceptions that would hold up
/// everything behind them: opening a session (`session/new`, `session/load`,
/// `session/resume`) and closing one run as tasks and answer when they are done. While one
/// is under way the loop goes on reading, so a `session/cancel`, a permission answer or a
/// request for another session is not kept waiting.
///
/// Order within one session is kept. A session that is being loaded or resumed has an id
/// the client already knows: messages that name it are held until it is open (or failed)
/// and handled then, in the order they came. A new session has no id before its answer.
/// After `session/close` the session is gone at once: a later message for it is answered
/// "no open session" without waiting for the sandbox to be destroyed.
struct Server {
    shared: Arc<Shared>,
    initialized: bool,
    /// Sessions being loaded or resumed, each with the lines that arrived for it meanwhile.
    opening: HashMap<String, Vec<Vec<u8>>>,
    /// Tasks that open a session. Dropped when the connection ends.
    opens: JoinSet<()>,
    /// Tasks that close a session. Waited for when the connection ends.
    closes: JoinSet<()>,
    /// A stored session finished opening (or failed to): its held lines can go on.
    opened_tx: mpsc::UnboundedSender<String>,
}

impl Server {
    fn initialize(&mut self, params: &Value) -> Result<Value, RpcError> {
        if !params["protocolVersion"].is_u64() {
            return Err(RpcError::invalid_params(
                "`protocolVersion` must be an integer",
            ));
        }
        if self.initialized {
            return Err(RpcError::invalid_request("already initialized"));
        }
        let startup = self.shared.opts.startup;
        let mut wire = crate::host_mode::HostOwned::NONE;
        // Absent or `null`: the client owns nothing (wire rule 1 of host mode).
        if let Some(value) = params
            .pointer("/clientCapabilities/_meta/sandcrab/hostOwned")
            .filter(|v| !v.is_null())
        {
            let names = value
                .as_array()
                .ok_or_else(|| RpcError::invalid_params("hostOwned must be an array"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .filter(|s| s.trim() != "none")
                        .ok_or_else(|| RpcError::invalid_params("hostOwned requires feature names"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            wire = crate::host_mode::HostOwned::parse_names(names)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        }
        let conflict = if wire.isolation && !startup.isolation {
            Some((
                "host_mode_violation",
                "isolation requires acp --host-sandbox",
            ))
        } else if wire.sessions && self.shared.opts.sessions_dir_explicit {
            Some((
                "host_mode_conflict",
                "sessions conflicts with --sessions-dir",
            ))
        } else if wire.compaction && self.shared.opts.compact_at_explicit {
            Some((
                "host_mode_conflict",
                "compaction conflicts with --compact-at",
            ))
        } else {
            None
        };
        if let Some((kind, message)) = conflict {
            let mut err = RpcError::invalid_params(message);
            err.data = Some(json!({"kind":kind}));
            return Err(err);
        }
        // An extension that would run twice (host-owned here, a local adapter too) is
        // refused before any session starts. Nothing is inferred: an extension the
        // client does not claim stays disabled or keeps the injected adapter.
        let effective = startup.union(wire);
        crate::ports::ExtensionBindings::resolve(effective, self.shared.host.extensions())
            .map_err(|e| {
                RpcError::invalid_params(e.to_string())
                    .with_data(json!({"kind": "host_mode_conflict"}))
            })?;
        self.shared
            .effective
            .set(effective)
            .expect("first initialize");
        // `{}` advertises the capability; omitted, `null` or another type does not.
        let compaction_updates = !effective.compaction
            && params
                .pointer("/clientCapabilities/session/compaction")
                .is_some_and(Value::is_object);
        self.shared
            .compaction_updates
            .set(compaction_updates)
            .expect("first initialize");
        self.initialized = true;
        let stored = !effective.sessions && self.shared.host.sessions_dir().is_some();
        let mut session_caps = json!({
            "close": {},
            "additionalDirectories": {},
            "systemPrompt": {},
        });
        if stored {
            session_caps["resume"] = json!({});
        }
        // The client's version when we speak it, else ours: version 1 is the only one.
        Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {
                "_meta":{"sandcrab":{
                    "hostOwned":effective.names(),
                    "compactionUpdates":compaction_updates,
                }},
                "loadSession": stored,
                "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": false},
                "sessionCapabilities": session_caps,
            },
            "agentInfo": {
                "name": crate::names::NAME,
                "title": "Sandcrab coding agent",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "authMethods": [],
        }))
    }

    /// Start opening a session; the task answers request `id`.
    fn start_open(&mut self, id: &Value, how: Open, params: &Value) -> Result<(), RpcError> {
        let stored = match how {
            Open::New => None,
            Open::Load | Open::Resume => {
                let Some(sid) = params["sessionId"].as_str() else {
                    return Err(RpcError::invalid_params("`sessionId` is missing"));
                };
                let open = self.shared.sessions.lock().expect("lock");
                if open.open.contains_key(sid) || self.opening.contains_key(sid) {
                    return Err(RpcError::invalid_request(format!(
                        "session `{sid}` is already open on this connection"
                    )));
                }
                Some(sid.to_owned())
            }
        };
        if let Some(sid) = &stored {
            self.opening.insert(sid.clone(), Vec::new());
        }
        let (shared, id, params) = (self.shared.clone(), id.clone(), params.clone());
        let opened = self.opened_tx.clone();
        self.opens.spawn(async move {
            let result = shared.clone().open(how, params.clone()).await;
            // The client knows the session id only from the answer: commands come after it.
            let commands_for = match &result {
                Ok(r) if !shared.effective.get().is_some_and(|o| o.compaction) => r["sessionId"]
                    .as_str()
                    .or_else(|| params["sessionId"].as_str())
                    .map(str::to_owned),
                _ => None,
            };
            shared.conn.respond(&id, result);
            if let Some(sid) = commands_for {
                shared.conn.update(&sid, map::available_commands());
            }
            if let Some(sid) = stored {
                let _ = opened.send(sid);
            }
        });
        Ok(())
    }

    /// A stored session is open (or failed to open): handle what arrived for it meanwhile.
    fn finish_open(&mut self, session: &str) {
        for line in self.opening.remove(session).unwrap_or_default() {
            self.handle(&line);
        }
    }

    /// Close a session; a task answers request `id` once its sandbox is destroyed.
    fn start_close(&mut self, id: &Value, params: &Value) -> Result<(), RpcError> {
        let session = self.shared.session(params)?;
        self.shared
            .sessions
            .lock()
            .expect("lock")
            .open
            .remove(&session.id);
        let _ = session.engine.close();
        let (shared, id) = (self.shared.clone(), id.clone());
        self.closes.spawn(async move {
            session.wait_closed().await;
            shared.host.release(&session.id).await;
            shared.conn.respond(&id, Ok(json!({})));
        });
        Ok(())
    }

    fn request(&mut self, id: &Value, method: &str, params: &Value) {
        if !self.initialized && method != "initialize" {
            let e = RpcError::invalid_request(
                "the connection is not initialized: send `initialize` first",
            );
            self.shared.conn.respond(id, Err(e));
            return;
        }
        // `Ok(None)`: the answer is sent later (by a task, or when the turn ends).
        let later =
            |r: Result<(), RpcError>| -> Result<Option<Value>, RpcError> { r.map(|()| None) };
        let shared = self.shared.clone();
        let result = match method {
            "initialize" => self.initialize(params).map(Some),
            "session/new" => later(self.start_open(id, Open::New, params)),
            "session/load" => later(self.start_open(id, Open::Load, params)),
            "session/resume" => later(self.start_open(id, Open::Resume, params)),
            "session/set_mode" => shared.session(params).and_then(|s| {
                let Some(mode) = params["modeId"].as_str() else {
                    return Err(RpcError::invalid_params("`modeId` is missing"));
                };
                shared.set_mode(&s, mode).map(|()| Some(json!({})))
            }),
            "session/set_config_option" => shared.set_config_option(params).map(Some),
            "session/prompt" => later(shared.prompt(id, params)),
            "session/cancel" => {
                shared.cancel(params);
                Ok(Some(Value::Null))
            }
            "session/close" => later(self.start_close(id, params)),
            other => Err(RpcError::method_not_found(other)),
        };
        match result {
            Ok(None) => {}
            Ok(Some(v)) => self.shared.conn.respond(id, Ok(v)),
            Err(e) => self.shared.conn.respond(id, Err(e)),
        }
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "session/cancel" => self.shared.cancel(params),
            "$/cancel_request" => self.shared.cancel_request(params),
            // A notification nobody knows is ignored, as JSON-RPC asks.
            other => tracing::debug!("ignored notification `{other}`"),
        }
    }

    /// The lines held for the session `params` names, when that session is still opening.
    fn held_for(&mut self, params: &Value) -> Option<&mut Vec<Vec<u8>>> {
        self.opening.get_mut(params["sessionId"].as_str()?)
    }

    fn handle(&mut self, line: &[u8]) {
        match rpc::parse(line) {
            Incoming::Request { id, method, params } => {
                // A second load of the same session is refused at once, not held.
                let opens = matches!(method.as_str(), "session/load" | "session/resume");
                if !opens
                    && let Some(held) = self.held_for(&params)
                    && held.len() < HELD_MAX
                {
                    held.push(line.to_vec());
                    return;
                }
                self.request(&id, &method, &params);
            }
            Incoming::Notification { method, params } => {
                if let Some(held) = self.held_for(&params)
                    && held.len() < HELD_MAX
                {
                    held.push(line.to_vec());
                    return;
                }
                self.notification(&method, &params);
            }
            Incoming::Response { id, result } => {
                if !self.shared.conn.resolve(&id, result) {
                    tracing::debug!("an answer to a request nobody waits for");
                }
            }
            Incoming::Invalid { id, error } => self.shared.conn.respond(&id, Err(error)),
        }
    }

    /// End every session: cancel what runs, destroy the sandboxes. All at the same time and
    /// within [`SHUTDOWN_BOUND`] in all: what is not done by then is left to the host's own
    /// shutdown (and the process's exit bound), not waited for session by session.
    async fn shutdown(&mut self) {
        let conn = &self.shared.conn;
        conn.close_pending();
        let sessions: Vec<Arc<Session>> = {
            let mut s = self.shared.sessions.lock().expect("lock");
            s.ending = true;
            s.open.drain().map(|(_, s)| s).collect()
        };
        // Sessions still opening: dropped (see `Shared::open`).
        self.opens.abort_all();
        for s in &sessions {
            let _ = s.engine.close();
        }
        let mut ending = JoinSet::new();
        for s in sessions {
            let host = self.shared.host.clone();
            ending.spawn(async move {
                s.wait_closed().await;
                host.release(&s.id).await;
            });
        }
        let closes = &mut self.closes;
        let all = async {
            while ending.join_next().await.is_some() {}
            while closes.join_next().await.is_some() {}
        };
        if tokio::time::timeout(SHUTDOWN_BOUND, all).await.is_err() {
            tracing::warn!(
                "closing the sessions took more than {SHUTDOWN_BOUND:?}; going on without"
            );
        }
    }
}

enum Frame {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

/// A line that is still arriving. Kept between calls of [`read_frame`], so that a call
/// that is dropped half-way (the read loop also waits for other things) loses nothing.
#[derive(Default)]
struct Partial {
    buf: Vec<u8>,
    over: bool,
}

/// The next line, without its newline. A line longer than `max` is read to its end and
/// reported, not kept. Cancel safe: what was read of an unfinished line stays in `partial`.
async fn read_frame<R: AsyncBufRead + Unpin>(
    r: &mut R,
    max: usize,
    partial: &mut Partial,
) -> std::io::Result<Frame> {
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            let Partial { buf, over } = std::mem::take(partial);
            return Ok(match (over, buf.is_empty()) {
                (true, _) => Frame::TooLong,
                (false, true) => Frame::Eof,
                (false, false) => Frame::Line(buf),
            });
        }
        let (take, done) = match avail.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        if !partial.over {
            if partial.buf.len() + take > max {
                partial.over = true;
                partial.buf = Vec::new();
            } else {
                partial.buf.extend_from_slice(&avail[..take]);
            }
        }
        r.consume(take);
        if done {
            let Partial { mut buf, over } = std::mem::take(partial);
            if over {
                return Ok(Frame::TooLong);
            }
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Frame::Line(buf));
        }
    }
}

/// What the read loop waits for.
enum Next {
    Shutdown,
    Frame(std::io::Result<Frame>),
    /// A stored session finished opening.
    Opened(String),
    /// A task ended; nothing to do but to forget it.
    Reaped,
}

/// Serve one client: newline-delimited JSON-RPC 2.0 on `reader` / `writer`, until the
/// reader ends or `shutdown` resolves. Every session is closed (its sandbox destroyed)
/// before this returns, or [`SHUTDOWN_BOUND`] has passed. Only protocol messages are
/// written to `writer`.
///
/// Bounded in memory and in time towards a client that does not read: at most
/// [`super::conn::QUEUE_MAX`] messages wait for the writer; while they do, no further line
/// is read from `reader` and no further event is passed on (see [`pump`]). At the end the
/// writer gets [`WRITER_DRAIN_BOUND`] to write what is queued, then it is dropped.
pub async fn serve<R, W>(
    mut reader: R,
    mut writer: W,
    host: Arc<dyn Host>,
    opts: ServerOptions,
    shutdown: impl Future<Output = ()>,
) -> ServeEnd
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (conn, mut out) = Conn::new();
    let written = conn.clone();
    let mut write = tokio::spawn(async move {
        while let Some(message) = out.recv().await {
            // The end mark ([`Conn::finish`]): everything before it has been written.
            if message.is_null() {
                break;
            }
            let mut line = message.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                // The client is gone; what is still queued has nobody to read it.
                break;
            }
            written.written();
        }
        written.writer_gone();
    });
    let ending = opts.ending.clone();
    let (opened_tx, mut opened_rx) = mpsc::unbounded_channel();
    let mut server = Server {
        shared: Arc::new(Shared {
            effective: Default::default(),
            compaction_updates: Default::default(),
            conn: conn.clone(),
            host,
            opts,
            sessions: Mutex::default(),
        }),
        initialized: false,
        opening: HashMap::new(),
        opens: JoinSet::new(),
        closes: JoinSet::new(),
        opened_tx,
    };
    let mut partial = Partial::default();
    tokio::pin!(shutdown);
    let end = loop {
        let next = tokio::select! {
            biased;
            () = &mut shutdown => Next::Shutdown,
            Some(session) = opened_rx.recv() => Next::Opened(session),
            Some(_) = server.opens.join_next() => Next::Reaped,
            Some(_) = server.closes.join_next() => Next::Reaped,
            // The next line is read once the answers to the earlier ones have room.
            f = async {
                conn.ready().await;
                read_frame(&mut reader, MAX_LINE_BYTES, &mut partial).await
            } => Next::Frame(f),
        };
        let line = match next {
            Next::Shutdown => break ServeEnd::Shutdown,
            Next::Opened(session) => {
                server.finish_open(&session);
                continue;
            }
            Next::Reaped => continue,
            Next::Frame(Ok(Frame::Line(l))) => l,
            Next::Frame(Ok(Frame::TooLong)) => {
                let e = RpcError::new(
                    rpc::PARSE_ERROR,
                    format!("Parse error: a line is longer than {MAX_LINE_BYTES} bytes"),
                );
                conn.respond(&Value::Null, Err(e));
                continue;
            }
            Next::Frame(Ok(Frame::Eof)) => break ServeEnd::Eof,
            Next::Frame(Err(e)) => {
                tracing::warn!("reading the client's messages: {e}");
                break ServeEnd::Eof;
            }
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        server.handle(&line);
    };
    // From here on the caller's exit bound runs, whatever ended the loop.
    if let Some(ending) = ending {
        ending.notify_one();
    }
    server.shutdown().await;
    drop(server);
    // Everything queued is written before the writer stops. Not by dropping the queue's
    // senders: a tool call that was cut off may still hold one. And not for ever: a client
    // that holds its end open without reading must not keep this from returning.
    conn.finish();
    if tokio::time::timeout(WRITER_DRAIN_BOUND, &mut write)
        .await
        .is_err()
    {
        tracing::warn!(
            "the client did not read the last messages within {WRITER_DRAIN_BOUND:?}; \
             they are dropped"
        );
        write.abort();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_planned_canonical_deduplicated_and_never_nested_across_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["work/sub", "lib", "skills"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("file"), "x").unwrap();
        let p = |s: &str| root.join(s).display().to_string();

        let d = plan_dirs(
            &p("work"),
            &[p("lib"), p("skills"), p("lib")],
            &[p("skills")],
        )
        .unwrap();
        assert_eq!(d.cwd, root.join("work"));
        assert_eq!(d.all.len(), 3);
        assert_eq!(d.mounts, d.all);
        assert!(!d.all[0].read_only && !d.all[1].read_only && d.all[2].read_only);

        // Inside the working directory, same mode: covered by its mount.
        let d = plan_dirs(&p("work"), &[p("work/sub"), p("work")], &[]).unwrap();
        assert_eq!(d.all.len(), 2);
        assert_eq!(d.mounts.len(), 1);
        assert_eq!(d.mounts[0].path, root.join("work"));
        // The working directory inside an additional read-write directory.
        let d = plan_dirs(&p("work/sub"), &[p("work")], &[]).unwrap();
        assert_eq!(d.cwd, root.join("work/sub"));
        assert_eq!(d.mounts.len(), 1);
        assert_eq!(d.mounts[0].path, root.join("work"));

        let err = |r: Result<SessionDirs, RpcError>| {
            let e = r.unwrap_err();
            assert_eq!(e.code, rpc::INVALID_PARAMS, "{e}");
            e.message
        };
        assert!(
            err(plan_dirs(&p("work"), &[p("work/sub")], &[p("work/sub")])).contains("cannot nest")
        );
        assert!(err(plan_dirs(&p("work/sub"), &[p("work")], &[p("work")])).contains("cannot nest"));
        assert!(err(plan_dirs(&p("work"), &[], &[p("work")])).contains("cannot be read-only"));
        assert!(err(plan_dirs(&p("work"), &[], &[p("lib")])).contains("not one of"));
        assert!(err(plan_dirs("work", &[], &[])).contains("absolute"));
        assert!(err(plan_dirs(&p("gone"), &[], &[])).contains("gone"));
        assert!(err(plan_dirs(&p("file"), &[], &[])).contains("not a directory"));
        assert!(err(plan_dirs(&p("work"), &["rel".into()], &[])).contains("absolute"));
    }

    #[test]
    fn the_clients_text_is_taken_in_append_mode_only() {
        let v = json!({"mode": "append", "content": [
            {"type": "text", "text": "You are Ada."},
            {"type": "text", "text": "Be brief."},
        ]});
        assert_eq!(
            appended_system_prompt(&v).unwrap().as_deref(),
            Some("You are Ada.\n\nBe brief.")
        );
        assert_eq!(appended_system_prompt(&Value::Null).unwrap(), None);
        assert_eq!(
            appended_system_prompt(&json!({"content": []})).unwrap(),
            None
        );
        assert!(appended_system_prompt(&json!({"mode": "override", "content": []})).is_err());
        assert!(
            appended_system_prompt(&json!({"content": [{"type": "image", "data": ""}]})).is_err()
        );
    }

    #[tokio::test]
    async fn frames_are_lines_and_a_line_too_long_is_skipped_whole() {
        let data = b"one\r\n\ntwo-is-too-long\nthree\nlast".to_vec();
        let mut r = tokio::io::BufReader::with_capacity(4, &data[..]);
        let mut seen = Vec::new();
        let mut partial = Partial::default();
        loop {
            match read_frame(&mut r, 8, &mut partial).await.unwrap() {
                Frame::Line(l) => seen.push(String::from_utf8(l).unwrap()),
                Frame::TooLong => seen.push("<too long>".into()),
                Frame::Eof => break,
            }
        }
        assert_eq!(seen, ["one", "", "<too long>", "three", "last"]);
    }

    /// L9: the read loop waits for several things at once, so a read that is dropped
    /// half-way through a line must not lose what it had.
    #[tokio::test]
    async fn a_read_that_is_dropped_half_way_loses_nothing() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut r = tokio::io::BufReader::with_capacity(4, rx);
        let mut partial = Partial::default();
        tx.write_all(b"{\"a\":").await.unwrap();
        let cut = tokio::time::timeout(
            Duration::from_millis(50),
            read_frame(&mut r, 64, &mut partial),
        )
        .await;
        assert!(cut.is_err(), "the line is not complete yet");
        tx.write_all(b"1}\n").await.unwrap();
        match read_frame(&mut r, 64, &mut partial).await.unwrap() {
            Frame::Line(l) => assert_eq!(l, b"{\"a\":1}"),
            _ => panic!("not a line"),
        }
    }

    /// L10: deltas that wait for a client that does not read become one.
    #[test]
    fn waiting_deltas_are_merged_by_kind_and_keep_their_order() {
        let mut b = VecDeque::new();
        let text = |t: &str| EventKind::TextDelta { text: t.into() };
        let think = |t: &str| EventKind::ThinkingDelta { text: t.into() };
        for ev in [
            think("a"),
            think("b"),
            text("c"),
            text("d"),
            think("e"),
            text("f"),
        ] {
            push_coalesced(&mut b, ev);
        }
        let seen: Vec<String> = b
            .iter()
            .map(|e| match e {
                EventKind::TextDelta { text } => format!("text:{text}"),
                EventKind::ThinkingDelta { text } => format!("think:{text}"),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(seen, ["think:ab", "text:cd", "think:e", "text:f"]);
    }

    /// A host with injected extension adapters: the only thing these tests need of one.
    struct AdapterHost(crate::ports::ExtensionPlugins);

    #[async_trait]
    impl Host for AdapterHost {
        fn default_model(&self) -> String {
            "test-model".into()
        }

        fn models(&self) -> Vec<String> {
            Vec::new()
        }

        fn llm(&self, _session: &str, _model: &str) -> Result<Arc<dyn LlmClient>, RpcError> {
            Err(RpcError::internal("no model in this test"))
        }

        fn sessions_dir(&self) -> Option<PathBuf> {
            None
        }

        async fn open(&self, _session: &str, _dirs: &SessionDirs) -> Result<Opened, RpcError> {
            Err(RpcError::internal("no sandbox in this test"))
        }

        async fn release(&self, _session: &str) {}

        fn extensions(&self) -> crate::ports::ExtensionPlugins {
            self.0.clone()
        }
    }

    fn server_with(host: AdapterHost) -> Server {
        let (conn, _out) = Conn::new();
        let (opened_tx, _opened_rx) = mpsc::unbounded_channel();
        Server {
            shared: Arc::new(Shared {
                effective: std::sync::OnceLock::new(),
                conn,
                host: Arc::new(host),
                opts: ServerOptions::default(),
                sessions: Mutex::default(),
                compaction_updates: Default::default(),
            }),
            initialized: false,
            opening: HashMap::new(),
            opens: JoinSet::new(),
            closes: JoinSet::new(),
            opened_tx,
        }
    }

    #[tokio::test]
    async fn a_host_owned_extension_with_an_injected_adapter_is_refused_at_initialize() {
        use crate::ports::ExtensionPlugins;
        use crate::ports::knowledge::fake::FakeKnowledge;

        let params = |names: Value| {
            json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{
                "hostOwned":names
            }}}})
        };
        let knowledge = || {
            Some(Arc::new(FakeKnowledge::new("alice"))
                as Arc<dyn crate::ports::knowledge::KnowledgeProvider>)
        };
        let mut server = server_with(AdapterHost(ExtensionPlugins {
            memory: None,
            knowledge: knowledge(),
        }));
        // The host claims an extension it also injects: it would run twice.
        let err = server
            .initialize(&params(json!(["knowledge"])))
            .unwrap_err();
        assert_eq!(err.code, rpc::INVALID_PARAMS);
        assert_eq!(err.data.unwrap()["kind"], "host_mode_conflict");

        // Without the claim the injected adapter is not a conflict.
        let mut server = server_with(AdapterHost(ExtensionPlugins {
            memory: None,
            knowledge: knowledge(),
        }));
        let r = server.initialize(&params(json!([]))).unwrap();
        assert_eq!(
            r["agentCapabilities"]["_meta"]["sandcrab"]["hostOwned"],
            json!([])
        );
    }
}
