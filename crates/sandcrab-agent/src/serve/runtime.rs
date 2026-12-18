use super::wire::{ApiError, MountParam};
use sandcrab_sdk::{HostMount, MountMode, MountPolicy};
use std::path::Path;

pub fn resolve_mounts(
    backend: &str,
    policy: &MountPolicy,
    requested: &[MountParam],
) -> Result<Vec<HostMount>, ApiError> {
    let invalid = |message: String| ApiError::invalid("sandcrab.mounts", message);
    let mut mounts = Vec::with_capacity(requested.len());
    for input in requested {
        let host = Path::new(&input.host);
        if !host.is_absolute() {
            return Err(invalid(format!(
                "host mount {} must be absolute",
                input.host
            )));
        }
        let source = host
            .canonicalize()
            .map_err(|e| invalid(format!("{}: {e}", input.host)))?;
        let target = Path::new(&input.guest);
        if backend == "firecracker" {
            return Err(invalid(format!(
                "firecracker does not support host mount {} -> {}",
                input.host, input.guest
            )));
        }
        if backend == "libkrun" && source != target {
            return Err(invalid(format!(
                "libkrun requires the same host and guest path for mount {} -> {}",
                input.host, input.guest
            )));
        }
        let mode = if input.read_only {
            MountMode::ReadOnly
        } else {
            MountMode::ReadWrite
        };
        let mut mount = HostMount::new(source, mode);
        mount.guest_path = Some(target.into());
        mounts.push(mount);
    }
    policy
        .resolve(&mounts, &[])
        .map_err(|e| invalid(e.to_string()))?;
    Ok(mounts)
}

/// The saved settings as `crab serve` reads them. `crab login chatgpt` makes `chatgpt` the
/// saved default, which `crab serve` never runs: that default is passed over as if none
/// were saved (a saved key still counts). A `chatgpt` named by a flag or a variable is still
/// refused.
fn saved_for_serve(mut saved: provider::Saved) -> provider::Saved {
    if saved.provider == Some(provider::ProviderArg::Chatgpt) {
        saved.provider = None;
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandcrab_sdk::MountRoot;

    #[test]
    fn serve_passes_over_a_saved_chatgpt_default() {
        use provider::{ProviderArg, ProviderRequest, Saved, Secret};
        let saved = saved_for_serve(Saved {
            provider: Some(ProviderArg::Chatgpt),
            keys: vec![(ProviderArg::Anthropic, Secret::new("ant-saved"))],
            ..Saved::default()
        });
        assert_eq!(saved.provider, None);
        let req = ProviderRequest {
            saved: Some(&saved),
            ..ProviderRequest::default()
        };
        let none = |_: &str| None;
        let p = provider::resolve(&req, &none).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        // Another saved default is kept.
        let other = saved_for_serve(Saved {
            provider: Some(ProviderArg::Openrouter),
            ..Saved::default()
        });
        assert_eq!(other.provider, Some(ProviderArg::Openrouter));
    }

    #[test]
    fn libkrun_refuses_remapping_before_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let policy = MountPolicy::new(
            vec![MountRoot {
                path: root.clone(),
                max_mode: MountMode::ReadWrite,
            }],
            vec![],
        )
        .unwrap();
        let mount = MountParam {
            host: root.display().to_string(),
            guest: "/workspace".into(),
            read_only: true,
        };
        let error = resolve_mounts("libkrun", &policy, &[mount]).unwrap_err();
        assert_eq!(error.status, 400);
        for part in ["libkrun", root.to_str().unwrap(), "/workspace"] {
            assert!(error.body.error.message.contains(part));
        }
    }
}

use super::{
    http::{Body, json},
    translate::{self, InputAction, ResponseTranslator},
    wire::*,
};
use crate::{
    cli::{Cli, ServeArgs},
    engine::{
        self, EngineConfig, EngineHandle, SessionStorage,
        exec::{SandboxExecutor, SandboxSpawner, ToolExecutor, fake::FakeExecutor},
    },
    llm::provider,
    ports::store::{FileSessionStore, SessionStore},
    session,
    settings::SettingsStore,
    store,
};
use bytes::Bytes;
use http::{Method, Request, Response};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use sandcrab_sdk::{MountRoot, Sandbox, SandboxConfig, Sandcrab};
use serde_json::{Value, json as value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, watch};

struct Spawner(Arc<Sandcrab>, SandboxConfig);
#[async_trait::async_trait]
impl SandboxSpawner for Spawner {
    async fn spawn(&self) -> Result<Sandbox, String> {
        self.0
            .spawn(self.1.clone())
            .await
            .map_err(|e| e.to_string())
    }
}

pub struct SandboxServeHost {
    backend: String,
    sandbox: Option<Arc<Sandcrab>>,
    policy: MountPolicy,
    provider: provider::ResolvedProvider,
    options: provider::ClientOptions,
    template: String,
    args: ServeArgs,
    #[cfg(feature = "docker")]
    _lifeline: Option<crate::acp::reaper::Lifeline>,
}

pub trait ServeHost: Send + Sync {
    fn model(&self) -> &str;
    fn models(&self) -> Vec<String>;
    fn configure(
        &self,
        req: &CreateResponseRequest,
        model: &str,
    ) -> Result<(EngineConfig, store::SessionSpec), ApiError>;
    /// How long a live session may go without a turn before it is closed; its next request
    /// resumes it from its journal. `None`: it stays live until deleted or shut down.
    fn session_idle_timeout(&self) -> Option<Duration>;
}

pub(super) fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(ErrorType::ServerError, e.to_string(), None, None)
}
fn missing() -> ApiError {
    ApiError::new(ErrorType::NotFoundError, "not found", None, None)
}
fn conflict(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorType::ConflictError, msg, None, None)
}
pub(super) fn stored(e: store::StoreError) -> ApiError {
    use store::StoreError::*;
    match e {
        NotFound(_) => missing(),
        Locked { .. } | Changed { .. } => conflict(e.to_string()),
        BadId(_) | BadTitle(_) => ApiError::invalid("session", e.to_string()),
        other => internal(other),
    }
}

impl ServeHost for SandboxServeHost {
    fn model(&self) -> &str {
        &self.provider.model
    }
    fn models(&self) -> Vec<String> {
        let mut models = vec![DEFAULT_MODEL_ALIAS.to_string(), self.model().to_owned()];
        if self.provider.wire == provider::WireApi::AnthropicMessages {
            models.extend(crate::acp::host::KNOWN_MODELS.map(str::to_string));
        }
        let mut seen = HashSet::new();
        models.retain(|m| seen.insert(m.clone()));
        models
    }
    fn configure(
        &self,
        req: &CreateResponseRequest,
        model: &str,
    ) -> Result<(EngineConfig, store::SessionSpec), ApiError> {
        let param = req.sandcrab.as_ref();
        let template = param
            .and_then(|p| p.template.clone())
            .unwrap_or_else(|| self.template.clone());
        let mut config = SandboxConfig::from_template(&template).ttl(None);
        config.default_cwd = param.and_then(|p| p.cwd.as_ref()).map(PathBuf::from);
        config.host_mounts = resolve_mounts(
            &self.backend,
            &self.policy,
            param.map_or(&[], |p| p.mounts.as_slice()),
        )?;
        let mounts = config
            .host_mounts
            .iter()
            .map(|m| store::MountSpec {
                source: store::MountSource::Host {
                    host: m.path.clone(),
                },
                guest: m.guest_path.clone().unwrap_or_else(|| m.path.clone()),
                read_only: !m.mode.is_writable(),
            })
            .collect();
        let spec = store::SessionSpec {
            template: template.clone(),
            backend: self.backend.clone(),
            mounts,
            cwd: param.and_then(|p| p.cwd.clone()),
            ..Default::default()
        };
        let exec: Arc<dyn ToolExecutor> = match &self.sandbox {
            Some(sc) => Arc::new(SandboxExecutor::lazy(Arc::new(Spawner(sc.clone(), config)))),
            None => Arc::new(FakeExecutor::lazy()),
        };
        let provider = provider::ResolvedProvider {
            model: model.to_owned(),
            ..self.provider.clone()
        };
        let mut opts = self.options.clone();
        if let Some(n) = req.max_output_tokens {
            opts.max_tokens = Some(n);
        }
        let llm = provider::build_client(&provider, &opts).map_err(internal)?;
        let (caller, names) = translate::caller_tool_definitions(&req.tools);
        let mut tools = crate::tools::anthropic_tools(&sandcrab_sdk::tool_definitions());
        tools.extend(caller);
        let mut system = crate::prompt::system_prompt(&crate::prompt::PromptContext {
            template,
            cwd: spec.cwd.clone().unwrap_or_else(|| "/workspace".into()),
            ..Default::default()
        });
        if let Some(s) = &req.instructions {
            system.push('\n');
            system.push_str(s);
        }
        let mut cfg = EngineConfig::new(llm, exec, system, tools);
        cfg.caller_tools = names;
        cfg.sandbox_idle_timeout = (self.args.sandbox_idle_timeout > 0)
            .then(|| Duration::from_secs(self.args.sandbox_idle_timeout));
        cfg.caller_tool_timeout = Duration::from_secs(self.args.caller_tool_timeout);
        Ok((cfg, spec))
    }
    fn session_idle_timeout(&self) -> Option<Duration> {
        (self.args.session_idle_timeout > 0)
            .then(|| Duration::from_secs(self.args.session_idle_timeout))
    }
}

/// Live state of every session. Held only briefly and never across a slow await: work on
/// one session that takes time (spawning or closing its engine, waiting for compaction,
/// reading its journal) holds that session's gate instead.
#[derive(Default)]
struct Index {
    sessions: HashMap<String, Live>,
    responses: HashMap<String, Arc<Reply>>,
    waiting: HashMap<String, HashSet<String>>,
    /// One per session that is live or has a request or a close in flight. A request, a
    /// delete or an idle close holds it while it changes the session outside the index.
    gates: HashMap<String, Arc<Mutex<()>>>,
}
impl Index {
    fn waits(&self, session: &str) -> bool {
        self.waiting.values().any(|owners| owners.contains(session))
    }
    fn gate(&mut self, session: &str) -> Arc<Mutex<()>> {
        self.gates.entry(session.to_owned()).or_default().clone()
    }
    /// Forget the gate of a session that is not live once nobody holds or awaits it.
    fn release_gate(&mut self, session: &str) {
        if !self.sessions.contains_key(session)
            && self
                .gates
                .get(session)
                .is_some_and(|gate| Arc::strong_count(gate) == 1)
        {
            self.gates.remove(session);
        }
    }
    fn forget_waits(&mut self, session: &str) {
        self.waiting.retain(|_, owners| {
            owners.remove(session);
            !owners.is_empty()
        });
    }
    fn forget_call(&mut self, id: &str, session: &str) {
        if let Some(owners) = self.waiting.get_mut(id) {
            owners.remove(session);
            if owners.is_empty() {
                self.waiting.remove(id);
            }
        }
    }
}

struct Live {
    engine: EngineHandle,
    last: String,
    /// The current response is not terminal yet.
    running: bool,
    /// The engine runs a turn: from the operation that starts or resumes it until its
    /// `TurnFinished`. A caller-tool pause ends the response while the turn goes on, and a
    /// caller-tool timeout resumes it with no response open.
    turn_active: bool,
    seq: u64,
    /// The model the engine was started with.
    model: String,
    spec: store::SessionSpec,
}

/// What a request found of a live session.
struct Current {
    engine: EngineHandle,
    running: bool,
    seq: u64,
    model: String,
    spec: store::SessionSpec,
}
pub(super) struct Reply {
    pub(super) session: String,
    pub(super) data: std::sync::Mutex<ReplyData>,
    pub(super) changed: watch::Sender<u64>,
}
pub(super) struct ReplyData {
    pub(super) translator: ResponseTranslator,
    pub(super) frames: Vec<SseEvent>,
}
pub struct ServeCore {
    host: Arc<dyn ServeHost>,
    dir: PathBuf,
    index: Mutex<Index>,
}

impl ServeCore {
    /// The session store under this server's sessions directory.
    fn session_store(&self) -> Arc<dyn SessionStore> {
        Arc::new(FileSessionStore::new(self.dir.clone()))
    }

    pub async fn new(cli: &Cli, args: &ServeArgs) -> anyhow::Result<Self> {
        let state = std::path::absolute(session::state_root(cli)?)?;
        let dir = std::path::absolute(
            args.sessions_dir
                .clone()
                .unwrap_or_else(|| store::sessions_dir(&state)),
        )?;
        store::create_private_dir(&dir)?;
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(&dir)?;
        anyhow::ensure!(
            metadata.is_dir()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & 0o077 == 0,
            "sessions directory must be private and owned by this user"
        );
        let policy = MountPolicy::new(
            args.allowed_roots
                .iter()
                .map(|p| MountRoot {
                    path: p.clone(),
                    max_mode: MountMode::ReadWrite,
                })
                .collect(),
            vec![state.clone(), dir.clone()],
        )?;
        let settings = SettingsStore::new(&state);
        let saved = saved_for_serve(settings.saved()?);
        let mut pr = cli.provider_request();
        pr.saved = Some(&saved);
        // Given so that a `chatgpt` choice resolves, and is then refused for what it is.
        let chatgpt_file = crate::llm::siwc::file_in(&state.join("agent"));
        pr.chatgpt_file = Some(&chatgpt_file);
        let lookup = |k: &str| std::env::var(k).ok();
        let provider = match provider::resolve(&pr, &lookup) {
            Err(provider::ResolveError::NotSignedIn { .. }) => {
                anyhow::bail!("{}", provider::CHATGPT_SERVE_REFUSAL)
            }
            other => other?,
        };
        anyhow::ensure!(
            provider.provider != provider::ProviderArg::Chatgpt,
            "{}",
            provider::CHATGPT_SERVE_REFUSAL
        );
        let (backend, source) =
            crate::cli::choose_backend(cli.backend, settings.load()?.backend.as_deref())
                .map_err(anyhow::Error::msg)?;
        let mut cli = cli.clone();
        cli.backend = Some(backend);
        let sandbox = if args.fake_executor {
            None
        } else {
            let sc = session::ready_sandcrab_with(
                &cli,
                backend,
                source,
                Some(policy.clone()),
                Some(Duration::ZERO),
            )
            .await?;
            eprintln!(
                "{}",
                session::backend_line(
                    backend.name(),
                    sc.backend_capabilities(),
                    session::enforces_disk_limit(&sc)
                )
            );
            Some(Arc::new(sc))
        };
        #[cfg(feature = "docker")]
        let lifeline = if let Some(sc) = sandbox.as_ref().filter(|_| backend.name() == "docker") {
            sc.reap_orphans(sandcrab_sdk::ReapScope::Owned).await?;
            if args.no_orphan_watch {
                None
            } else {
                Some(
                    crate::acp::reaper::arm(
                        &state,
                        &session::crabd_path(&cli),
                        sandcrab_sdk::docker::process_start(std::process::id()),
                    )
                    .await
                    .map_err(anyhow::Error::msg)?,
                )
            }
        } else {
            None
        };
        let host = SandboxServeHost {
            backend: backend.name().into(),
            sandbox,
            policy,
            provider,
            options: cli.client_options(&lookup),
            args: args.clone(),
            template: cli
                .template
                .unwrap_or_else(|| crate::cli::DEFAULT_TEMPLATE.into()),
            #[cfg(feature = "docker")]
            _lifeline: lifeline,
        };
        Ok(Self {
            host: Arc::new(host),
            dir,
            index: Mutex::new(Index::default()),
        })
    }
    pub async fn shutdown(&self) {
        let closing: Vec<_> = {
            let mut index = self.index.lock().await;
            let sessions = std::mem::take(&mut index.sessions);
            sessions
                .into_values()
                .map(|live| {
                    let reply = index.responses.get(&live.last).cloned();
                    (live, reply)
                })
                .collect()
        };
        let mut tasks = tokio::task::JoinSet::new();
        for (live, reply) in closing {
            tasks.spawn(close(live.engine, live.seq, reply));
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
}

/// Close an engine and wait for its `Closed`. The events after `after` go to `reply`, the
/// response that was open, so that a client following it sees how it ended.
async fn close(engine: EngineHandle, after: u64, reply: Option<Arc<Reply>>) {
    let mut events = engine.subscribe(after);
    let _ = engine.close();
    while let Some(event) = events.recv().await {
        if let Some(reply) = &reply {
            {
                let mut d = reply.data.lock().unwrap();
                d.translator.push(&event);
                let frames = d.translator.take_events();
                d.frames.extend(frames);
            }
            reply.changed.send_modify(|v| *v += 1);
        }
        if matches!(event.kind, engine::EventKind::Closed { .. }) {
            break;
        }
    }
}

fn summary(index: &Index, s: store::SessionSummary) -> Value {
    let live = index.sessions.get(&s.id);
    let mut v = value!(s);
    v["active"] = value!(live.is_some());
    v["last_response_id"] = value!(live.map(|l| &l.last));
    v
}

/// A continued session keeps the sandbox it was made with: what a request leaves out comes
/// from the session, and what it sends must match it ([`same_sandbox`]).
fn inherit(
    req: &CreateResponseRequest,
    spec: &store::SessionSpec,
) -> Result<CreateResponseRequest, ApiError> {
    let mut req = req.clone();
    let param = req.sandcrab.get_or_insert_with(|| SandcrabParam {
        session_id: None,
        template: None,
        cwd: None,
        mounts: Vec::new(),
    });
    if param.template.is_none() {
        param.template = Some(spec.template.clone());
    }
    if param.cwd.is_none() {
        param.cwd.clone_from(&spec.cwd);
    }
    if param.mounts.is_empty() {
        param.mounts = spec
            .mounts
            .iter()
            .map(|m| match &m.source {
                store::MountSource::Host { host } => Ok(MountParam {
                    host: host.display().to_string(),
                    guest: m.guest.display().to_string(),
                    read_only: m.read_only,
                }),
                _ => Err(conflict(format!("session mount {m} cannot be served"))),
            })
            .collect::<Result<_, _>>()?;
    }
    Ok(req)
}

/// Refuse a request whose sandbox differs from the session's.
fn same_sandbox(
    session: &store::SessionSpec,
    requested: &store::SessionSpec,
) -> Result<(), ApiError> {
    let differs = if session.template != requested.template {
        "template"
    } else if session.cwd != requested.cwd {
        "cwd"
    } else if !store::same_mounts(&session.mounts, &requested.mounts) {
        "mounts"
    } else {
        return Ok(());
    };
    Err(conflict(format!(
        "session {differs} differs from the request"
    )))
}

async fn submit(engine: &EngineHandle, answers: &[(String, Value)]) -> Result<(), ApiError> {
    engine
        .submit_tool_results(
            answers
                .iter()
                .map(|(id, v)| (id.clone(), v.clone(), false))
                .collect(),
        )
        .await
        .map_err(internal)?
        .map_err(|ids| conflict(format!("calls no longer waiting: {}", ids.join(", "))))
}

impl ServeCore {
    pub(super) async fn route(
        self: &Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<Body>, ApiError> {
        let (head, body) = req.into_parts();
        let path = head.uri.path();
        if head.method == Method::GET && path == "/v1/models" {
            return Ok(json(
                200,
                value!({"object":"list","data":self.host.models().into_iter().map(|id|value!({"id":id,"object":"model","created":0,"owned_by":"sandcrab"})).collect::<Vec<_>>() }),
            ));
        }
        if head.method == Method::POST && path == "/v1/responses" {
            let bytes = body.collect().await.map_err(internal)?.to_bytes();
            let req = CreateResponseRequest::parse(&bytes)?;
            let (stream, background) = (req.stream, req.background);
            let reply = self
                .start(req, serde_json::from_slice(&bytes).map_err(internal)?)
                .await?;
            return reply.answer(stream, background, None).await;
        }
        if let Some(rest) = path.strip_prefix("/v1/responses/") {
            let id = rest.strip_suffix("/cancel").unwrap_or(rest);
            // A stored response is read from disk without the index lock.
            let known = self.index.lock().await.responses.get(id).cloned();
            let reply = match known {
                Some(reply) => reply,
                None => super::replay::load(&self.dir, id)?,
            };
            if head.method == Method::POST && rest != id {
                let status = reply.data.lock().unwrap().translator.response().status;
                match status {
                    ResponseStatus::Cancelled => (),
                    ResponseStatus::Queued | ResponseStatus::InProgress => {
                        let engine = self
                            .index
                            .lock()
                            .await
                            .sessions
                            .get(&reply.session)
                            .map(|live| live.engine.clone())
                            .ok_or_else(missing)?;
                        engine.cancel().map_err(internal)?;
                    }
                    _ => return Err(ApiError::invalid("id", "response already finished")),
                }
                return reply.answer(false, false, None).await;
            }
            if head.method != Method::GET || rest != id {
                return Err(missing());
            }
            let mut stream = false;
            let mut after = None;
            for pair in head
                .uri
                .query()
                .unwrap_or("")
                .split('&')
                .filter(|p| !p.is_empty())
            {
                match pair.split_once('=') {
                    Some(("stream", "true")) => stream = true,
                    Some(("stream", "false")) => (),
                    Some(("starting_after", s)) => {
                        after = Some(s.parse().map_err(|_| {
                            ApiError::invalid("starting_after", "expected a sequence number")
                        })?)
                    }
                    _ => return Err(ApiError::invalid("query", "unknown response query")),
                }
            }
            return reply.answer(stream, true, after).await;
        }
        if path == "/v1/sessions" && head.method == Method::GET {
            let list = store::list(&self.dir).map_err(stored)?;
            let index = self.index.lock().await;
            return Ok(json(
                200,
                value!({"object":"list","data":list.into_iter().map(|s| summary(&index, s)).collect::<Vec<_>>() }),
            ));
        }
        let id = path.strip_prefix("/v1/sessions/").ok_or_else(missing)?;
        if !store::valid_session_id(id) {
            return Err(ApiError::invalid("session_id", "invalid session id"));
        }
        match head.method {
            Method::GET => {
                let s = store::summarize_id(&self.dir, id).map_err(stored)?;
                Ok(json(200, summary(&*self.index.lock().await, s)))
            }
            Method::PATCH => {
                let data = body.collect().await.map_err(internal)?.to_bytes();
                let v: Value = serde_json::from_slice(&data)
                    .map_err(|e| ApiError::invalid("title", e.to_string()))?;
                let title = v
                    .get("title")
                    .filter(|t| t.is_null() || t.is_string())
                    .filter(|_| v.as_object().is_some_and(|o| o.len() == 1))
                    .ok_or_else(|| ApiError::invalid("title", "expected a title string or null"))?
                    .as_str();
                let engine = self
                    .index
                    .lock()
                    .await
                    .sessions
                    .get(id)
                    .map(|live| live.engine.clone());
                let s = match engine {
                    Some(engine) => match engine.set_title(title).await {
                        Ok(s) => s,
                        Err(engine::SetTitleError::Store(e)) => return Err(stored(e)),
                        // Closed meanwhile (deleted or idle): its journal is free again.
                        Err(engine::SetTitleError::Stopped(_)) => {
                            self.session_store().set_title(id, title).map_err(stored)?
                        }
                    },
                    None => self.session_store().set_title(id, title).map_err(stored)?,
                };
                Ok(json(200, summary(&*self.index.lock().await, s)))
            }
            Method::DELETE => {
                // Wait for a request or an idle close that is changing this session.
                let gate = self.index.lock().await.gate(id);
                let held = gate.lock_owned().await;
                let closing = {
                    let mut index = self.index.lock().await;
                    let live = index.sessions.remove(id);
                    let reply = live
                        .as_ref()
                        .and_then(|l| index.responses.get(&l.last).cloned());
                    live.map(|live| (live, reply))
                };
                // Destroying the sandbox takes time: the other sessions go on meanwhile.
                if let Some((live, reply)) = closing {
                    close(live.engine, live.seq, reply).await;
                }
                let sessions = self.session_store();
                let deleted = sessions.delete(id).map_err(stored).and_then(|()| {
                    let receipts = self.dir.join(format!("{id}.responses"));
                    if receipts.is_dir() {
                        std::fs::remove_dir_all(receipts).map_err(internal)?;
                    }
                    Ok(())
                });
                drop(held);
                {
                    let mut index = self.index.lock().await;
                    index.responses.retain(|_, r| r.session != id);
                    index.forget_waits(id);
                    index.release_gate(id);
                }
                deleted?;
                Ok(json(200, value!({"id":id,"deleted":true})))
            }
            _ => Err(missing()),
        }
    }

    async fn start(
        self: &Arc<Self>,
        req: CreateResponseRequest,
        raw: Value,
    ) -> Result<Arc<Reply>, ApiError> {
        let input = req
            .input
            .as_ref()
            .ok_or_else(|| ApiError::invalid("input", "missing input"))?;
        let mut answers = translate::trailing_tool_answers(input)?;
        let mut sid = req.sandcrab.as_ref().and_then(|p| p.session_id.clone());
        if let Some(previous) = &req.previous_response_id {
            let known = self
                .index
                .lock()
                .await
                .responses
                .get(previous)
                .map(|reply| reply.session.clone());
            // A stored response is read from disk without the index lock.
            let previous = match known {
                Some(session) => session,
                None => super::replay::load(&self.dir, previous)?.session.clone(),
            };
            if sid.as_ref().is_some_and(|s| *s != previous) {
                return Err(conflict("response belongs to another session"));
            }
            sid = Some(previous);
        }
        let (sid, resume, gate) = {
            let mut index = self.index.lock().await;
            let answers_only = matches!(
                input,
                ResponseInput::Items(items) if items.len() == answers.len()
            );
            if sid.is_none()
                && !answers_only
                && answers
                    .iter()
                    .all(|(id, _)| !index.waiting.contains_key(id))
            {
                // No live turn owns these outputs: it timed out, the daemon restarted or
                // closed the session, or another server made the calls. The explicit
                // history they end starts a new session instead.
                answers.clear();
            }
            for (id, _) in &answers {
                let owner = index
                    .waiting
                    .get(id)
                    .ok_or_else(|| conflict(format!("call {id} is not waiting")))?;
                match &sid {
                    Some(s) if !owner.contains(s) => {
                        return Err(conflict("caller outputs belong to different sessions"));
                    }
                    None if owner.len() != 1 => {
                        return Err(conflict("ambiguous call id: supply previous_response_id"));
                    }
                    None => sid = owner.iter().next().cloned(),
                    _ => (),
                }
            }
            let resume = sid.is_some();
            let sid = sid.unwrap_or_else(store::new_session_id);
            if !store::valid_session_id(&sid) {
                return Err(ApiError::invalid("session_id", "invalid session id"));
            }
            let gate = index.gate(&sid);
            (sid, resume, gate)
        };
        // Requests for one session take turns; other sessions are not held up.
        let held = gate.lock_owned().await;
        let result = self
            .start_gated(&req, raw, input, &answers, &sid, resume)
            .await;
        drop(held);
        self.index.lock().await.release_gate(&sid);
        result
    }

    /// The rest of [`Self::start`], holding the session's gate. The index lock is taken
    /// only to read and update it: never across spawning, compaction or journal reads.
    async fn start_gated(
        self: &Arc<Self>,
        req: &CreateResponseRequest,
        raw: Value,
        input: &ResponseInput,
        answers: &[(String, Value)],
        sid: &str,
        resume: bool,
    ) -> Result<Arc<Reply>, ApiError> {
        let current = {
            let index = self.index.lock().await;
            match index.sessions.get(sid) {
                Some(live) => {
                    if answers.is_empty() {
                        if live.running {
                            return Err(conflict("session already has a running response"));
                        }
                        if index.waits(sid) {
                            return Err(conflict("session waits for caller tools"));
                        }
                        // A caller-tool timeout resumed the turn after its response ended.
                        if live.turn_active {
                            return Err(conflict("session is still finishing a turn"));
                        }
                    }
                    Some(Current {
                        engine: live.engine.clone(),
                        running: live.running,
                        seq: live.seq,
                        model: live.model.clone(),
                        spec: live.spec.clone(),
                    })
                }
                None => None,
            }
        };
        let mut resumed = None;
        let base = match &current {
            Some(current) => Some(current.spec.clone()),
            None if resume => {
                let (loaded, storage) =
                    SessionStorage::resume_locked(self.session_store(), sid).map_err(stored)?;
                let spec = loaded.spec.clone();
                resumed = Some((loaded, storage));
                Some(spec)
            }
            None => None,
        };
        let effective = match &base {
            Some(spec) => inherit(req, spec)?,
            None => req.clone(),
        };
        let model = match &current {
            // The engine keeps the model it was started with.
            Some(current) => current.model.clone(),
            None => req
                .model
                .as_deref()
                .filter(|m| *m != DEFAULT_MODEL_ALIAS && *m != OLD_MODEL_ALIAS)
                .unwrap_or(self.host.model())
                .to_owned(),
        };
        let (mut cfg, spec) = self.host.configure(&effective, &model)?;
        if let Some(base) = &base {
            same_sandbox(base, &spec)?;
        }
        let translated = if answers.is_empty() {
            Some(translate::translate_input(input)?)
        } else {
            None
        };
        let running = current.as_ref().is_some_and(|c| c.running);
        let (engine, seq, fresh) = match current {
            Some(current) => (current.engine, current.seq, None),
            None => {
                cfg.session_id = sid.to_owned();
                let (storage, seq) = match resumed {
                    Some((loaded, storage)) => {
                        let seq = self
                            .session_store()
                            .read_events(sid, 0)
                            .map_err(stored)?
                            .last()
                            .map_or(0, |e| e.seq);
                        cfg.history = loaded.messages;
                        cfg.turns = loaded.turns;
                        cfg.usage = loaded.totals;
                        (storage, seq)
                    }
                    None => {
                        if let Some(t) = &translated {
                            cfg.history = t.history.clone();
                            for i in &t.instructions {
                                cfg.system.push('\n');
                                cfg.system.push_str(i);
                            }
                        }
                        let mut storage = SessionStorage::create(
                            self.session_store(),
                            store::SessionHeader::new(sid, &model, &cfg.system, spec.clone()),
                        )
                        .map_err(stored)?;
                        storage
                            .journal_mut()
                            .append(&store::Record::Step(store::StepRecord {
                                ts: store::now_ts(),
                                turn: 0,
                                step: 0,
                                model: model.clone(),
                                base: 0,
                                messages: std::borrow::Cow::Borrowed(&cfg.history),
                                totals: Default::default(),
                                compaction: None,
                                provider: None,
                            }))
                            .map_err(stored)?;
                        (storage, 0)
                    }
                };
                cfg.store = Some(storage);
                let (engine, _) = engine::start(cfg);
                (engine, seq, Some(spec))
            }
        };
        if running {
            // The answers resume the response that is still open.
            submit(&engine, answers).await?;
            let (last, reply) = {
                let mut index = self.index.lock().await;
                for (id, _) in answers {
                    index.forget_call(id, sid);
                }
                let last = index
                    .sessions
                    .get(sid)
                    .map(|live| live.last.clone())
                    .ok_or_else(missing)?;
                let reply = index.responses.get(&last).cloned();
                (last, reply)
            };
            return match reply {
                Some(reply) => Ok(reply),
                None => super::replay::load(&self.dir, &last),
            };
        }
        let id = format!("resp_{}.{}", sid, uuid::Uuid::new_v4().simple());
        let created = chrono::Utc::now().timestamp() as u64;
        super::replay::save(
            &self.dir,
            &id,
            &super::replay::Receipt {
                session: sid.to_owned(),
                model: model.clone(),
                created,
                after: seq,
                request: raw,
            },
        )
        .map_err(internal)?;
        if !answers.is_empty() {
            // This waits for a compaction in progress: without the index lock.
            submit(&engine, answers).await?;
        }
        let events = engine.subscribe(seq);
        let reply = {
            let mut index = self.index.lock().await;
            if let Some(t) = translated {
                match t.action {
                    InputAction::Continue => engine.continue_turn(),
                    InputAction::Prompt(s) => engine.prompt(s),
                    InputAction::AnswerWaiting => return Err(conflict("no waiting tool")),
                }
                .map_err(internal)?;
            }
            let mut translator = ResponseTranslator::new(&id, &model, created, req);
            let frames = translator.take_events();
            let reply = Arc::new(Reply {
                session: sid.to_owned(),
                data: std::sync::Mutex::new(ReplyData { translator, frames }),
                changed: watch::channel(0).0,
            });
            let live = index
                .sessions
                .entry(sid.to_owned())
                .or_insert_with(|| Live {
                    engine: engine.clone(),
                    last: String::new(),
                    running: false,
                    turn_active: false,
                    seq,
                    model: model.clone(),
                    spec: fresh.unwrap_or_default(),
                });
            live.running = true;
            live.turn_active = true;
            live.last = id.clone();
            for (call, _) in answers {
                index.forget_call(call, sid);
            }
            index.responses.insert(id.clone(), reply.clone());
            reply
        };
        tokio::spawn(
            self.clone()
                .forward(sid.to_owned(), id, reply.clone(), events),
        );
        Ok(reply)
    }

    /// Feed one response from its session's events and keep the index in step with the
    /// engine, until the turn is over or a later response takes the session. Then close
    /// the session once it has stayed idle.
    async fn forward(
        self: Arc<Self>,
        sid: String,
        id: String,
        current: Arc<Reply>,
        mut events: engine::Events,
    ) {
        let mut turn_over = false;
        while let Some(event) = events.recv().await {
            turn_over = matches!(
                event.kind,
                engine::EventKind::TurnFinished { .. } | engine::EventKind::Closed { .. }
            );
            let mut guard = self.index.lock().await;
            let index = &mut *guard;
            match index.sessions.get_mut(&sid) {
                Some(live) if live.last == id => {
                    live.seq = event.seq;
                    if turn_over {
                        live.turn_active = false;
                    }
                }
                // Gone, or a later response follows the session now.
                _ => {
                    turn_over = false;
                    break;
                }
            }
            // The engine decides when a call stops waiting, whatever response is open: a
            // cancel or a timeout can end a call that this response never announced.
            if let engine::EventKind::ToolCallFinished { outcome, .. } = &event.kind {
                index.forget_call(&outcome.id, &sid);
            }
            if turn_over {
                index.forget_waits(&sid);
            }
            let changed = {
                let mut d = current.data.lock().unwrap();
                if d.translator.is_terminal() {
                    false
                } else {
                    d.translator.push(&event);
                    let frames = d.translator.take_events();
                    d.frames.extend(frames);
                    if d.translator.is_terminal() {
                        if let Some(live) = index.sessions.get_mut(&sid) {
                            live.running = false;
                        }
                        for call in d.translator.waiting_call_ids() {
                            index
                                .waiting
                                .entry(call.clone())
                                .or_default()
                                .insert(sid.clone());
                        }
                        if super::replay::finish(&self.dir, &id, event.seq).is_ok() {
                            index.responses.remove(&id);
                        }
                    }
                    true
                }
            };
            drop(guard);
            if changed {
                current.changed.send_modify(|v| *v += 1);
            }
            if turn_over {
                break;
            }
        }
        if turn_over && let Some(after) = self.host.session_idle_timeout() {
            self.evict_when_idle(&sid, &id, after).await;
        }
    }

    /// Close a session that has had no turn for `after`, so that the daemon holds only the
    /// sessions in use. Its next request resumes it from its journal.
    async fn evict_when_idle(&self, sid: &str, id: &str, after: Duration) {
        loop {
            tokio::time::sleep(after).await;
            let Some(gate) = self.index.lock().await.gates.get(sid).cloned() else {
                return;
            };
            // A request is changing the session: look again later.
            let Ok(held) = gate.try_lock_owned() else {
                continue;
            };
            let closing = {
                let mut index = self.index.lock().await;
                let idle = index
                    .sessions
                    .get(sid)
                    .filter(|live| live.last == id)
                    .map(|live| !live.running && !live.turn_active);
                match idle {
                    Some(true) if !index.waits(sid) => index.sessions.remove(sid),
                    Some(_) => continue,
                    // Gone, or a later response closes it in turn.
                    None => None,
                }
            };
            if let Some(live) = closing {
                close(live.engine, live.seq, None).await;
            }
            drop(held);
            self.index.lock().await.release_gate(sid);
            return;
        }
    }
}

impl Reply {
    async fn answer(
        self: &Arc<Self>,
        stream: bool,
        immediate: bool,
        after: Option<u64>,
    ) -> Result<Response<Body>, ApiError> {
        let mut updates = self.changed.subscribe();
        let mut resp = if stream {
            let source = self.clone();
            let frames = futures_util::stream::unfold(
                (source, updates, 0usize),
                move |(source, mut updates, mut pos)| async move {
                    loop {
                        {
                            let d = source.data.lock().unwrap();
                            while let Some(ev) = d.frames.get(pos) {
                                pos += 1;
                                if after.is_none_or(|n| ev.sequence_number > n) {
                                    let frame = format!(
                                        "event: {}\ndata: {}\n\n",
                                        ev.event_type(),
                                        serde_json::to_string(ev).unwrap()
                                    );
                                    return Some((
                                        Ok::<_, std::convert::Infallible>(Frame::data(
                                            Bytes::from(frame),
                                        )),
                                        (source.clone(), updates, pos),
                                    ));
                                }
                            }
                            if d.translator.is_terminal() {
                                return None;
                            }
                        }
                        updates.changed().await.ok()?;
                    }
                },
            );
            Response::builder()
                .header("content-type", "text/event-stream; charset=utf-8")
                .header("cache-control", "no-cache")
                .body(StreamBody::new(frames).boxed_unsync())
                .unwrap()
        } else {
            loop {
                {
                    let d = self.data.lock().unwrap();
                    if immediate || d.translator.is_terminal() {
                        break json(200, d.translator.response());
                    }
                }
                updates.changed().await.map_err(internal)?;
            }
        };
        resp.headers_mut()
            .insert("x-sandcrab-session-id", self.session.parse().unwrap());
        Ok(resp)
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::llm::fake::{ScriptedLlm, reply, text, tool_use};

    struct Host {
        llm: Arc<ScriptedLlm>,
        exec: Arc<FakeExecutor>,
        caller_tool_timeout: Option<Duration>,
        idle: Option<Duration>,
        /// The sandbox of every configured request, in order.
        specs: std::sync::Mutex<Vec<store::SessionSpec>>,
    }
    impl Host {
        fn new(llm: Arc<ScriptedLlm>, exec: Arc<FakeExecutor>) -> Self {
            Self {
                llm,
                exec,
                caller_tool_timeout: None,
                idle: None,
                specs: Default::default(),
            }
        }
    }
    impl ServeHost for Host {
        fn model(&self) -> &str {
            "script"
        }
        fn models(&self) -> Vec<String> {
            vec!["script".into()]
        }
        fn configure(
            &self,
            req: &CreateResponseRequest,
            _: &str,
        ) -> Result<(EngineConfig, store::SessionSpec), ApiError> {
            let (mut tools, names) = translate::caller_tool_definitions(&req.tools);
            tools.extend(crate::tools::anthropic_tools(
                &sandcrab_sdk::tool_definitions(),
            ));
            let mut cfg = EngineConfig::new(self.llm.clone(), self.exec.clone(), "test", tools);
            cfg.caller_tools = names;
            if let Some(timeout) = self.caller_tool_timeout {
                cfg.caller_tool_timeout = timeout;
            }
            let param = req.sandcrab.as_ref();
            let spec = store::SessionSpec {
                template: param.and_then(|p| p.template.clone()).unwrap_or_default(),
                cwd: param.and_then(|p| p.cwd.clone()),
                mounts: param
                    .map_or(&[][..], |p| p.mounts.as_slice())
                    .iter()
                    .map(|m| store::MountSpec {
                        source: store::MountSource::Host {
                            host: m.host.clone().into(),
                        },
                        guest: m.guest.clone().into(),
                        read_only: m.read_only,
                    })
                    .collect(),
                ..Default::default()
            };
            self.specs.lock().unwrap().push(spec.clone());
            Ok((cfg, spec))
        }
        fn session_idle_timeout(&self) -> Option<Duration> {
            self.idle
        }
    }
    fn core(dir: &Path, host: Arc<Host>) -> Arc<ServeCore> {
        Arc::new(ServeCore {
            host,
            dir: dir.to_owned(),
            index: Default::default(),
        })
    }
    async fn body(reply: Arc<Reply>) -> Result<Value, ApiError> {
        let bytes = reply
            .answer(false, false, None)
            .await?
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        Ok(serde_json::from_slice(&bytes).unwrap())
    }
    async fn response(core: &Arc<ServeCore>, req: Value) -> Result<Value, ApiError> {
        let reply = core
            .start(serde_json::from_value(req.clone()).unwrap(), req)
            .await?;
        body(reply).await
    }
    /// Wait until the index satisfies `done`.
    async fn until(core: &Arc<ServeCore>, done: impl Fn(&Index) -> bool) {
        for _ in 0..500 {
            if done(&*core.index.lock().await) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the session index never reached the expected state");
    }
    fn caller_tools() -> Value {
        value!([{"type":"function","name":"ask"}])
    }
    #[tokio::test]
    async fn parallel_caller_outputs_resume_the_mixed_round() {
        for previous in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let llm = Arc::new(ScriptedLlm::new(vec![
                reply(
                    vec![
                        tool_use("c1", "ask", value!({})),
                        tool_use("s1", "bash", value!({"command":"pwd"})),
                        tool_use("c2", "ask", value!({})),
                    ],
                    "tool_use",
                ),
                reply(vec![text("done")], "end_turn"),
            ]));
            let exec = Arc::new(FakeExecutor::lazy());
            let core = core(tmp.path(), Arc::new(Host::new(llm.clone(), exec.clone())));
            let tools = value!([{"type":"function","name":"ask"}]);
            let first = response(&core, value!({"input":"go","tools":tools}))
                .await
                .unwrap();
            assert_eq!(first["status"], "completed", "{first}");
            let mut items = if previous {
                vec![]
            } else {
                first["output"].as_array().unwrap().clone()
            };
            for id in ["c1", "c2"] {
                items.push(value!({"type":"function_call_output","call_id":id,"output":"yes"}));
            }
            let mut follow = value!({"input":items,"tools":tools});
            if previous {
                follow["previous_response_id"] = first["id"].clone();
            }
            let second = response(&core, follow).await.unwrap();
            assert_eq!(second["status"], "completed", "{second}");
            assert_eq!(llm.requests().len(), 2);
            assert_eq!(exec.calls().len(), 1);
            assert_eq!(response(&core,value!({"input":[{"type":"function_call_output","call_id":"c1","output":"again"}]})).await.unwrap_err().status,409);
            core.shutdown().await;
        }
    }
    #[tokio::test]
    async fn failed_lazy_start_can_retry_in_the_same_session() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = Arc::new(FakeExecutor::lazy());
        exec.set_ready(Err("unavailable".into()));
        let call = |id: &str| {
            reply(
                vec![tool_use(id, "bash", value!({"command":"pwd"}))],
                "tool_use",
            )
        };
        let host = Host::new(
            Arc::new(ScriptedLlm::new(vec![
                call("a"),
                call("b"),
                reply(vec![text("done")], "end_turn"),
            ])),
            exec.clone(),
        );
        let core = core(tmp.path(), Arc::new(host));
        let first = response(&core, value!({"input":"go"})).await.unwrap();
        assert_eq!(first["status"], "failed");
        assert_eq!(first["error"]["code"], "server_error");
        exec.set_ready(Ok(()));
        let next = response(
            &core,
            value!({"input":"retry","previous_response_id":first["id"]}),
        )
        .await
        .unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        assert_eq!(exec.calls().len(), 1);
        core.shutdown().await;
    }
    #[tokio::test]
    async fn a_cancelled_partial_answer_leaves_no_call_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(
                vec![
                    tool_use("c1", "ask", value!({})),
                    tool_use("c2", "ask", value!({})),
                ],
                "tool_use",
            ),
            reply(vec![text("fresh")], "end_turn"),
        ]));
        let host = Host::new(llm, Arc::new(FakeExecutor::lazy()));
        let core = core(tmp.path(), Arc::new(host));
        let first = response(&core, value!({"input":"go","tools":caller_tools()}))
            .await
            .unwrap();
        assert_eq!(first["status"], "completed", "{first}");
        let partial = value!({
            "input":[{"type":"function_call_output","call_id":"c1","output":"yes"}],
            "tools":caller_tools(),
            "previous_response_id":first["id"]
        });
        let second = core
            .start(serde_json::from_value(partial.clone()).unwrap(), partial)
            .await
            .unwrap();
        let engine = core.index.lock().await.sessions[&second.session]
            .engine
            .clone();
        engine.cancel().unwrap();
        let second = body(second).await.unwrap();
        assert_eq!(second["status"], "cancelled", "{second}");
        // The cancel ended c2 too, although this response never announced it.
        assert!(core.index.lock().await.waiting.is_empty());
        let next = response(
            &core,
            value!({"input":"again","previous_response_id":second["id"]}),
        )
        .await
        .unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        core.shutdown().await;
    }
    #[tokio::test]
    async fn a_prompt_waits_for_the_turn_a_caller_timeout_resumed() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(
            ScriptedLlm::new(vec![
                reply(vec![tool_use("c1", "ask", value!({}))], "tool_use"),
                reply(vec![text("after the timeout")], "end_turn"),
                reply(vec![text("second")], "end_turn"),
            ])
            .with_delay(Duration::from_millis(300)),
        );
        let mut host = Host::new(llm.clone(), Arc::new(FakeExecutor::lazy()));
        host.caller_tool_timeout = Some(Duration::from_millis(50));
        let core = core(tmp.path(), Arc::new(host));
        let first = response(&core, value!({"input":"go","tools":caller_tools()}))
            .await
            .unwrap();
        assert_eq!(first["status"], "completed", "{first}");
        // The call times out and the engine sends that to the model: the turn goes on
        // with no response open.
        until(&core, |index| index.waiting.is_empty()).await;
        let next = value!({"input":"next","previous_response_id":first["id"]});
        assert_eq!(response(&core, next.clone()).await.unwrap_err().status, 409);
        until(&core, |index| {
            index.sessions.values().all(|live| !live.turn_active)
        })
        .await;
        let second = response(&core, next).await.unwrap();
        assert_eq!(second["status"], "completed", "{second}");
        assert_eq!(
            second["output"][0]["content"][0]["text"], "second",
            "{second}"
        );
        assert_eq!(llm.requests().len(), 3);
        core.shutdown().await;
    }
    #[tokio::test]
    async fn an_idle_session_closes_and_resumes_from_its_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(vec![text("one")], "end_turn"),
            reply(vec![text("two")], "end_turn"),
        ]));
        let mut host = Host::new(llm.clone(), Arc::new(FakeExecutor::lazy()));
        host.idle = Some(Duration::from_millis(50));
        let core = core(tmp.path(), Arc::new(host));
        let first = response(&core, value!({"input":"go"})).await.unwrap();
        assert_eq!(first["status"], "completed", "{first}");
        until(&core, |index| {
            index.sessions.is_empty() && index.gates.is_empty()
        })
        .await;
        let next = response(
            &core,
            value!({"input":"again","previous_response_id":first["id"]}),
        )
        .await
        .unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        // The resumed engine goes on from the stored conversation.
        let requests = llm.requests();
        assert_eq!(requests[1].len(), 3, "{:?}", requests[1]);
        core.shutdown().await;
    }
    #[tokio::test]
    async fn a_busy_session_does_not_hold_up_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(vec![text("one")], "end_turn"),
            reply(vec![text("two")], "end_turn"),
            reply(vec![text("three")], "end_turn"),
        ]));
        let core = core(
            tmp.path(),
            Arc::new(Host::new(llm, Arc::new(FakeExecutor::lazy()))),
        );
        let first = response(&core, value!({"input":"go"})).await.unwrap();
        let sid = core
            .index
            .lock()
            .await
            .sessions
            .keys()
            .next()
            .unwrap()
            .clone();
        // Hold the session the way a slow sandbox teardown or a compaction does.
        let gate = core.index.lock().await.gate(&sid);
        let held = gate.lock_owned().await;
        let queued = tokio::spawn({
            let core = core.clone();
            let req = value!({"input":"next","previous_response_id":first["id"]});
            async move { response(&core, req).await }
        });
        let other = tokio::time::timeout(
            Duration::from_secs(5),
            response(&core, value!({"input":"elsewhere"})),
        )
        .await
        .expect("another session is not held up")
        .unwrap();
        assert_eq!(other["status"], "completed", "{other}");
        assert!(!queued.is_finished());
        drop(held);
        let next = queued.await.unwrap().unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        core.shutdown().await;
    }
    #[tokio::test]
    async fn a_continued_session_keeps_its_sandbox_across_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(vec![text("one")], "end_turn"),
            reply(vec![text("two")], "end_turn"),
        ]));
        let host = Arc::new(Host::new(llm, Arc::new(FakeExecutor::lazy())));
        let sandbox = value!({
            "template":"python",
            "cwd":"/work",
            "mounts":[{"host":"/srv/data","guest":"/data","read_only":true}]
        });
        let before = core(tmp.path(), host.clone());
        let first = response(&before, value!({"input":"go","sandcrab":sandbox}))
            .await
            .unwrap();
        assert_eq!(first["status"], "completed", "{first}");
        let other = value!({
            "input":"next",
            "previous_response_id":first["id"],
            "sandcrab":{"template":"node"}
        });
        assert_eq!(
            response(&before, other.clone()).await.unwrap_err().status,
            409
        );
        before.shutdown().await;
        // A restarted daemon resumes the session from its journal.
        let after = core(tmp.path(), host.clone());
        assert_eq!(response(&after, other).await.unwrap_err().status, 409);
        let next = response(
            &after,
            value!({"input":"next","previous_response_id":first["id"]}),
        )
        .await
        .unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        let spec = host.specs.lock().unwrap().last().cloned().unwrap();
        assert_eq!(spec.template, "python");
        assert_eq!(spec.cwd.as_deref(), Some("/work"));
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].guest, Path::new("/data"));
        assert!(spec.mounts[0].read_only);
        after.shutdown().await;
    }
    #[tokio::test]
    async fn explicit_history_after_a_caller_timeout_starts_a_new_session() {
        let tmp = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(vec![tool_use("c1", "ask", value!({}))], "tool_use"),
            reply(vec![text("gave up")], "end_turn"),
            reply(vec![text("thanks")], "end_turn"),
        ]));
        let mut host = Host::new(llm.clone(), Arc::new(FakeExecutor::lazy()));
        host.caller_tool_timeout = Some(Duration::from_millis(50));
        let core = core(tmp.path(), Arc::new(host));
        let first = response(&core, value!({"input":"go","tools":caller_tools()}))
            .await
            .unwrap();
        let call = first["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .cloned()
            .unwrap();
        until(&core, |index| {
            index.waiting.is_empty() && index.sessions.values().all(|live| !live.turn_active)
        })
        .await;
        let answer = value!({"type":"function_call_output","call_id":"c1","output":"late"});
        // Answers alone still need a call that waits for them.
        let alone = value!({"input":[answer.clone()],"tools":caller_tools()});
        assert_eq!(response(&core, alone).await.unwrap_err().status, 409);
        let history = value!({
            "input":[{"role":"user","content":"go"}, call, answer],
            "tools":caller_tools()
        });
        let next = response(&core, history).await.unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        assert_eq!(core.index.lock().await.sessions.len(), 2);
        let sent = serde_json::to_string(llm.requests().last().unwrap()).unwrap();
        assert!(sent.contains("late"), "{sent}");
        core.shutdown().await;
    }
}
