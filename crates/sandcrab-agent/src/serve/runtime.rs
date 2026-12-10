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

#[cfg(test)]
mod tests {
    use super::*;
    use sandcrab_sdk::MountRoot;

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
        self, EngineConfig, EngineHandle,
        exec::{SandboxExecutor, SandboxSpawner, ToolExecutor, fake::FakeExecutor},
    },
    llm::provider,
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
}

#[derive(Default)]
struct Index {
    sessions: HashMap<String, Live>,
    responses: HashMap<String, Arc<Reply>>,
    waiting: HashMap<String, HashSet<String>>,
}
impl Index {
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
    running: bool,
    seq: u64,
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
        let saved = settings.saved()?;
        let mut pr = cli.provider_request();
        pr.saved = Some(&saved);
        let lookup = |k: &str| std::env::var(k).ok();
        let provider = provider::resolve(&pr, &lookup)?;
        anyhow::ensure!(
            provider.provider != provider::ProviderArg::Codex,
            "provider codex requires interactive use"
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
        let sessions = std::mem::take(&mut self.index.lock().await.sessions);
        let mut tasks = tokio::task::JoinSet::new();
        for (_, live) in sessions {
            tasks.spawn(close(live.engine));
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
}
async fn close(engine: EngineHandle) {
    let mut events = engine.subscribe(0);
    let _ = engine.close();
    while let Some(e) = events.recv().await {
        if matches!(e.kind, engine::EventKind::Closed { .. }) {
            break;
        }
    }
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
            let index = self.index.lock().await;
            let reply = match index.responses.get(id) {
                Some(reply) => reply.clone(),
                None => super::replay::load(&self.dir, id)?,
            };
            if head.method == Method::POST && rest != id {
                let status = reply.data.lock().unwrap().translator.response().status;
                match status {
                    ResponseStatus::Cancelled => (),
                    ResponseStatus::Queued | ResponseStatus::InProgress => index
                        .sessions
                        .get(&reply.session)
                        .ok_or_else(missing)?
                        .engine
                        .cancel()
                        .map_err(internal)?,
                    _ => return Err(ApiError::invalid("id", "response already finished")),
                }
                drop(index);
                return reply.answer(false, false, None).await;
            }
            drop(index);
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
        let mut index = self.index.lock().await;
        let summary = |s: store::SessionSummary| {
            let live = index.sessions.get(&s.id);
            let mut v = value!(s);
            v["active"] = value!(live.is_some());
            v["last_response_id"] = value!(live.map(|l| &l.last));
            v
        };
        if path == "/v1/sessions" && head.method == Method::GET {
            return Ok(json(
                200,
                value!({"object":"list","data":store::list(&self.dir).map_err(stored)?.into_iter().map(summary).collect::<Vec<_>>() }),
            ));
        }
        let id = path.strip_prefix("/v1/sessions/").ok_or_else(missing)?;
        if !store::valid_session_id(id) {
            return Err(ApiError::invalid("session_id", "invalid session id"));
        }
        match head.method {
            Method::GET => Ok(json(
                200,
                summary(store::summarize_id(&self.dir, id).map_err(stored)?),
            )),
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
                let s = if let Some(live) = index.sessions.get(id) {
                    live.engine.set_title(title).await.map_err(|e| match e {
                        engine::SetTitleError::Store(e) => stored(e),
                        other => internal(other),
                    })?
                } else {
                    store::set_title(&self.dir, id, title).map_err(stored)?
                };
                Ok(json(200, summary(s)))
            }
            Method::DELETE => {
                if let Some(live) = index.sessions.remove(id) {
                    let mut events = live.engine.subscribe(live.seq);
                    live.engine.close().map_err(internal)?;
                    while let Some(event) = events.recv().await {
                        if let Some(reply) = index.responses.get(&live.last) {
                            let mut d = reply.data.lock().unwrap();
                            d.translator.push(&event);
                            let frames = d.translator.take_events();
                            d.frames.extend(frames);
                            reply.changed.send_modify(|v| *v += 1);
                        }
                        if matches!(event.kind, engine::EventKind::Closed { .. }) {
                            break;
                        }
                    }
                }
                store::delete(&self.dir, id).map_err(stored)?;
                let receipts = self.dir.join(format!("{id}.responses"));
                if receipts.is_dir() {
                    std::fs::remove_dir_all(receipts).map_err(internal)?;
                }
                index.responses.retain(|_, r| r.session != id);
                index.forget_waits(id);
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
        let answers = translate::trailing_tool_answers(input)?;
        let mut index = self.index.lock().await;
        let mut sid = req.sandcrab.as_ref().and_then(|p| p.session_id.clone());
        if let Some(previous) = &req.previous_response_id {
            let previous = match index.responses.get(previous) {
                Some(reply) => reply.session.clone(),
                None => super::replay::load(&self.dir, previous)?.session.clone(),
            };
            if sid.as_ref().is_some_and(|s| *s != previous) {
                return Err(conflict("response belongs to another session"));
            }
            sid = Some(previous.clone());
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
        let model = req
            .model
            .as_deref()
            .filter(|m| *m != DEFAULT_MODEL_ALIAS)
            .unwrap_or(self.host.model());
        let (mut cfg, spec) = self.host.configure(&req, model)?;
        let translated = if answers.is_empty() {
            Some(translate::translate_input(input)?)
        } else {
            None
        };
        if let Some(live) = index.sessions.get(&sid) {
            if live.running && answers.is_empty() {
                return Err(conflict("session already has a running response"));
            }
            if answers.is_empty() && index.waiting.values().any(|s| s.contains(&sid)) {
                return Err(conflict("session waits for caller tools"));
            }
            if req.sandcrab.as_ref().is_some_and(|s| !s.mounts.is_empty())
                && !store::same_mounts(&spec.mounts, &live.spec.mounts)
            {
                return Err(conflict("session mounts differ"));
            }
        } else {
            cfg.session_id = sid.clone();
            let path = store::journal_path(&self.dir, &sid);
            let mut seq = 0;
            let mut writer = if resume {
                let (loaded, writer) =
                    store::SessionWriter::resume_locked(&path).map_err(stored)?;
                if !store::same_mounts(&loaded.spec.mounts, &spec.mounts) {
                    return Err(conflict("stored session mounts differ"));
                }
                seq = store::read_events_id(&self.dir, &sid, 0)
                    .map_err(stored)?
                    .last()
                    .map_or(0, |e| e.seq);
                cfg.history = loaded.messages;
                cfg.turns = loaded.turns;
                cfg.usage = loaded.totals;
                writer
            } else {
                if let Some(t) = &translated {
                    cfg.history = t.history.clone();
                    for i in &t.instructions {
                        cfg.system.push('\n');
                        cfg.system.push_str(i);
                    }
                }
                store::SessionWriter::create(
                    &path,
                    store::SessionHeader::new(&sid, model, &cfg.system, spec.clone()),
                )
            };
            if !resume {
                writer
                    .append(&store::Record::Step(store::StepRecord {
                        ts: store::now_ts(),
                        turn: 0,
                        step: 0,
                        model: model.into(),
                        base: 0,
                        messages: std::borrow::Cow::Borrowed(&cfg.history),
                        totals: Default::default(),
                        compaction: None,
                    }))
                    .map_err(stored)?;
            }
            cfg.store = Some(writer);
            let (engine, _) = engine::start(cfg);
            index.sessions.insert(
                sid.clone(),
                Live {
                    engine,
                    last: String::new(),
                    running: false,
                    seq,
                    spec,
                },
            );
        }
        if let Some(live) = index.sessions.get(&sid).filter(|live| live.running) {
            live.engine
                .submit_tool_results(
                    answers
                        .iter()
                        .map(|(id, v)| (id.clone(), v.clone(), false))
                        .collect(),
                )
                .await
                .map_err(internal)?
                .map_err(|ids| conflict(format!("calls no longer waiting: {}", ids.join(", "))))?;
            let reply = index.responses[&live.last].clone();
            for (id, _) in answers {
                index.forget_call(&id, &sid);
            }
            return Ok(reply);
        }
        let live = index.sessions.get_mut(&sid).unwrap();
        let mut events = live.engine.subscribe(live.seq);
        let id = format!("resp_{}.{}", sid, uuid::Uuid::new_v4().simple());
        let created = chrono::Utc::now().timestamp() as u64;
        super::replay::save(
            &self.dir,
            &id,
            &super::replay::Receipt {
                session: sid.clone(),
                model: model.into(),
                created,
                after: live.seq,
                request: raw,
            },
        )
        .map_err(internal)?;
        if let Some(t) = translated {
            match t.action {
                InputAction::Continue => live.engine.continue_turn(),
                InputAction::Prompt(s) => live.engine.prompt(s),
                InputAction::AnswerWaiting => return Err(conflict("no waiting tool")),
            }
            .map_err(internal)?;
        } else {
            live.engine
                .submit_tool_results(
                    answers
                        .iter()
                        .map(|(id, v)| (id.clone(), v.clone(), false))
                        .collect(),
                )
                .await
                .map_err(internal)?
                .map_err(|ids| conflict(format!("calls no longer waiting: {}", ids.join(", "))))?;
        }

        let mut translator = ResponseTranslator::new(&id, model, created, &req);
        let frames = translator.take_events();
        let reply = Arc::new(Reply {
            session: sid.clone(),
            data: std::sync::Mutex::new(ReplyData { translator, frames }),
            changed: watch::channel(0).0,
        });
        live.running = true;
        live.last = id.clone();
        for (key, _) in answers {
            index.forget_call(&key, &sid);
        }
        index.responses.insert(id.clone(), reply.clone());
        let core = self.clone();
        let current = reply.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let mut index = core.index.lock().await;
                let Some(live) = index.sessions.get_mut(&sid) else {
                    break;
                };
                if live.last != id {
                    break;
                }
                live.seq = event.seq;
                if current.data.lock().unwrap().translator.is_terminal() {
                    if let engine::EventKind::ToolCallFinished { outcome, .. } = &event.kind {
                        index.forget_call(&outcome.id, &sid);
                    }
                    if matches!(
                        event.kind,
                        engine::EventKind::TurnFinished { .. } | engine::EventKind::Closed { .. }
                    ) {
                        index.forget_waits(&sid);
                        break;
                    }
                    continue;
                }
                let mut d = current.data.lock().unwrap();
                d.translator.push(&event);
                let frames = d.translator.take_events();
                d.frames.extend(frames);
                let ended = d.translator.is_terminal();
                if ended {
                    live.running = false;
                    for id in d.translator.waiting_call_ids() {
                        index
                            .waiting
                            .entry(id.clone())
                            .or_default()
                            .insert(sid.clone());
                    }
                }
                if ended && super::replay::finish(&core.dir, &id, event.seq).is_ok() {
                    index.responses.remove(&id);
                }
                current.changed.send_modify(|v| *v += 1);
                if ended && d.translator.waiting_call_ids().is_empty() {
                    break;
                }
            }
        });
        Ok(reply)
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

    struct Host(Arc<ScriptedLlm>, Arc<FakeExecutor>);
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
            let mut cfg = EngineConfig::new(self.0.clone(), self.1.clone(), "test", tools);
            cfg.caller_tools = names;
            Ok((cfg, Default::default()))
        }
    }
    fn core(dir: &Path, host: Host) -> Arc<ServeCore> {
        Arc::new(ServeCore {
            host: Arc::new(host),
            dir: dir.to_owned(),
            index: Default::default(),
        })
    }
    async fn response(core: &Arc<ServeCore>, req: Value) -> Result<Value, ApiError> {
        let reply = core
            .start(serde_json::from_value(req.clone()).unwrap(), req)
            .await?;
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
            let core = core(tmp.path(), Host(llm.clone(), exec.clone()));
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
        let host = Host(
            Arc::new(ScriptedLlm::new(vec![
                call("a"),
                call("b"),
                reply(vec![text("done")], "end_turn"),
            ])),
            exec.clone(),
        );
        let core = core(tmp.path(), host);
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
}
