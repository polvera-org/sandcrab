//! Open sessions only after validating ownership and trusted application grants.
use super::{Agent, BuildError, Engine, Execution, SandboxExecutor};
use crate::{
    catalog::ToolCatalog,
    engine::{
        self, CancelToken, EngineConfig, EngineHandle, Events, ExecutorInfo, SessionStorage,
        ToolExecutor,
    },
    ports::{
        engine::EngineServices,
        extensions::ExtensionTools,
        knowledge::KnowledgeScope,
        memory::MemoryScope,
        skills::{FileSkillSource, SkillScope, SkillStager, StagedMount},
    },
    store::{self, SessionHeader, SessionSpec, StoreError},
};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Configuration(#[from] BuildError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("invalid session scope: {0}")]
    Scope(&'static str),
    #[error("resume requires a session store and explicit authorization for this session")]
    Unauthorized,
    #[error("session belongs to another scope or model provider")]
    Incompatible,
    #[error("session preparation task failed")]
    Preparation(#[from] tokio::task::JoinError),
}

/// Trusted application inputs. Never populate grants from model arguments.
#[derive(Default)]
#[must_use]
pub struct SessionOptions {
    skills: SkillScope,
    memory: Option<MemoryScope>,
    knowledge: Option<KnowledgeScope>,
    scope: String,
    authorized: Option<String>,
}

impl SessionOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// A stable application-defined authorization boundary (tenant, workspace,
    /// principal). Only its digest is stored. Use distinct keys for distinct grants.
    pub fn scope(mut self, key: impl Into<String>) -> Self {
        self.scope = key.into();
        self
    }

    /// Call only after checking the current user's access to this exact id.
    pub fn authorize_resume(mut self, id: impl Into<String>) -> Self {
        self.authorized = Some(id.into());
        self
    }

    pub fn skill_scope(mut self, scope: SkillScope) -> Self {
        self.skills = scope;
        self
    }

    pub fn memory_scope(mut self, scope: MemoryScope) -> Self {
        self.memory = Some(scope);
        self
    }

    pub fn knowledge_scope(mut self, scope: KnowledgeScope) -> Self {
        self.knowledge = Some(scope);
        self
    }

    // Keep raw principal, tenant, host paths and collection grants out of the
    // journal. This compatibility check supplements the host's access decision.
    fn spec(&self) -> SessionSpec {
        use sha2::{Digest, Sha256};
        let memory = self
            .memory
            .as_ref()
            .map(|m| (&m.principal, &m.tenant, &m.collections));
        let knowledge = self
            .knowledge
            .as_ref()
            .map(|k| (&k.principal, &k.collections));
        let roots: Vec<_> = self
            .skills
            .roots
            .iter()
            .map(|r| {
                (
                    r.host.as_os_str().as_encoded_bytes(),
                    &r.guest,
                    matches!(r.layout, crate::skills::Layout::Flat),
                )
            })
            .collect();
        let key = json!([self.scope, memory, knowledge, roots]);
        let digest = Sha256::digest(key.to_string().as_bytes());
        SessionSpec {
            backend: "embedded".into(),
            template: format!("scope-v1-{digest:x}"),
            ..Default::default()
        }
    }
}

/// Inputs to an executor factory. Staged skills must be mounted read-only.
pub struct ExecutorOptions {
    pub session_id: String,
    pub skill_mount: Option<StagedMount>,
}

impl Agent {
    pub async fn start(
        &self,
        options: SessionOptions,
    ) -> Result<(EngineHandle, Events), OpenError> {
        self.open(None, options).await
    }

    /// Supply fresh scopes and [SessionOptions::authorize_resume] on every resume.
    pub async fn resume(
        &self,
        id: &str,
        options: SessionOptions,
    ) -> Result<(EngineHandle, Events), OpenError> {
        if self.settings.store.is_none() || options.authorized.as_deref() != Some(id) {
            return Err(OpenError::Unauthorized);
        }
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.into()).into());
        }
        self.open(Some(id.to_owned()), options).await
    }

    async fn open(
        &self,
        resume: Option<String>,
        options: SessionOptions,
    ) -> Result<(EngineHandle, Events), OpenError> {
        let s = &self.settings;
        if s.owned.skills && !options.skills.roots.is_empty() {
            return Err(OpenError::Scope("host-owned skills cannot use local roots"));
        }
        let spec = options.spec();
        let extensions =
            ExtensionTools::new(self.bindings.clone(), options.memory, options.knowledge)
                .map_err(OpenError::Scope)?;
        let engine = match &s.engine {
            Some(Engine::Shared(engine)) => Some(engine.clone()),
            Some(Engine::Factory(factory)) => {
                let engine = factory();
                s.check_engine(engine.as_ref())?;
                Some(engine)
            }
            None => None,
        };
        let mut id = resume.clone().unwrap_or_else(store::new_session_id);
        let mut storage = None;
        let mut loaded = None;
        if let Some(store) = s.store.clone() {
            let provider = self.model.provider();
            let header = SessionHeader::new(&id, self.model.model(), &s.system, spec)
                .with_provider(&provider.name, &provider.base_url);
            let (session_id, journal, seed) = tokio::task::spawn_blocking(move || {
                if let Some(id) = resume {
                    let (seed, journal) = SessionStorage::resume_locked(store, &id)?;
                    if seed.header.id != id
                        || seed.spec != header.spec
                        || seed.header.provider != header.provider
                        || seed.header.base_url != header.base_url
                    {
                        return Err(OpenError::Incompatible);
                    }
                    Ok((id, journal, Some(seed)))
                } else {
                    let (id, writer) = store.create(header)?;
                    Ok((id, SessionStorage::new(store, writer), None))
                }
            })
            .await??;
            id = session_id;
            storage = Some(journal);
            loaded = seed;
        }

        let source = s
            .skills
            .clone()
            .unwrap_or_else(|| Arc::new(FileSkillSource));
        let stager = s.stager.clone();
        let owned = s.owned;
        let (skills, mount) = tokio::task::spawn_blocking(move || {
            if owned.skills {
                return Ok((crate::skills::Skills::default(), None));
            }
            let catalog = source.discover(&options.skills);
            if let Some(stager) = stager {
                let staged = stager.stage(&catalog);
                let lease = staged.mount.map(|mount| Lease { stager, mount });
                if staged
                    .catalog
                    .entries
                    .iter()
                    .any(|entry| !catalog.entries.contains(entry))
                {
                    return Err(OpenError::Scope(
                        "staged skills differ from the authorized catalog",
                    ));
                }
                Ok((staged.catalog.index(), lease))
            } else {
                Ok((catalog.index(), None))
            }
        })
        .await??;

        // All fallible work precedes executor creation. There is no await between
        // acquiring the executor and handing shutdown responsibility to the session.
        let context = s.context.as_ref().map(|factory| factory());
        let execution = s.execution.as_ref().expect("validated execution choice");
        let inner: Option<Arc<dyn ToolExecutor>> = match execution {
            Execution::Factory(factory) => Some(factory(&ExecutorOptions {
                session_id: id.clone(),
                skill_mount: mount.as_ref().map(|lease| lease.mount.clone()),
            })),
            Execution::Sandbox(spawner) => Some(Arc::new(SandboxExecutor::lazy(spawner.clone()))),
            Execution::Disabled => None,
        };
        let exec = Arc::new(SessionExecutor {
            inner,
            allowed: s
                .tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect(),
            lease: std::sync::Mutex::new(mount),
        });
        let (deferred, mut tools) =
            if !s.origins.is_empty() || matches!(execution, Execution::Sandbox(_)) {
                let (catalog, direct) = ToolCatalog::assemble(
                    s.tools.clone(),
                    &s.origins,
                    matches!(execution, Execution::Sandbox(_)),
                );
                (Some(Arc::new(catalog)), direct)
            } else {
                (None, s.tools.clone())
            };
        tools.extend(s.callers.iter().cloned());
        tools.extend(extensions.schemas());
        let (exec, model) = extensions.wrap(exec, self.model.clone());
        let mut cfg = EngineConfig::new(model, exec, &s.system, tools);
        cfg.session_id = id;
        cfg.store = storage;
        cfg.deferred = deferred;
        cfg.caller_tools = s
            .callers
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        cfg.apply_policy(&s.limits.clone().unwrap_or_default(), owned);
        if let Some(max) = s.max_turns {
            cfg.max_turns = max.max(1);
        }
        cfg.preamble.extend(skills.render());
        if let Some(seed) = loaded {
            cfg.restore(seed);
            cfg.resume_skills(&skills, owned);
        }
        Ok(engine::start_with(cfg, EngineServices { engine, context }))
    }
}

// Own the mount from the moment staging succeeds, including while the
// blocking task's result is in transit to a potentially cancelled opener.
struct Lease {
    stager: Arc<dyn SkillStager + Send + Sync>,
    mount: StagedMount,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.stager.release(&self.mount);
    }
}

/// A model may invent tool names. Reject those before waking a sandbox or
/// reaching a host executor. Preserve dispatch_call so approval gates still run.
struct SessionExecutor {
    inner: Option<Arc<dyn ToolExecutor>>,
    allowed: std::collections::HashSet<String>,
    lease: std::sync::Mutex<Option<Lease>>,
}

fn unknown_tool() -> Value {
    json!({"error":{"code":"unknown_tool","message":"Tool not registered for this session"}})
}

#[async_trait::async_trait]
impl ToolExecutor for SessionExecutor {
    fn is_lazy(&self) -> bool {
        self.inner.as_ref().is_none_or(|exec| exec.is_lazy())
    }
    fn needs_sandbox(&self, name: &str) -> bool {
        self.allowed.contains(name)
            && self
                .inner
                .as_ref()
                .is_some_and(|exec| exec.needs_sandbox(name))
    }
    async fn ready(&self) -> Result<ExecutorInfo, String> {
        match &self.inner {
            Some(exec) => exec.ready().await,
            None => Ok(ExecutorInfo::default()),
        }
    }
    async fn dispatch_call(
        &self,
        call: engine::ToolCallRef<'_>,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, sandcrab_sdk::ToolError> {
        match &self.inner {
            Some(exec) if self.allowed.contains(call.name) => {
                exec.dispatch_call(call, input, cancel).await
            }
            _ => Ok(unknown_tool()),
        }
    }
    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, sandcrab_sdk::ToolError> {
        match &self.inner {
            Some(exec) if self.allowed.contains(name) => exec.dispatch(name, input, cancel).await,
            _ => Ok(unknown_tool()),
        }
    }
    async fn stop_idle(&self) -> Result<engine::IdleStop, String> {
        match &self.inner {
            Some(exec) => exec.stop_idle().await,
            None => Ok(engine::IdleStop::Nothing),
        }
    }
    async fn close(&self) -> Result<Option<String>, String> {
        let closed = match &self.inner {
            Some(exec) => exec.close().await,
            None => Ok(None),
        };
        let lease = self.lease.lock().expect("skill lease").take();
        drop(lease);
        closed
    }
}
