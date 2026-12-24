//! Compose a reusable agent. Building is synchronous and opens no sessions.
//! Shared clients are supplied as Arcs. Factories run once per session and must
//! return fresh state. Use [Agent::start] or [Agent::resume] inside a Tokio runtime.

//!
//! ```
//! use sandcrab_agent::{AgentBuilder, SessionOptions, engine::EventKind};
//! use sandcrab_agent::llm::fake::{ScriptedLlm, reply, text};
//! use std::sync::Arc;
//!
//! # #[tokio::main]
//! # async fn main() -> anyhow::Result<()> {
//! let model = Arc::new(ScriptedLlm::new(vec![reply(vec![text("Ready")], "end_turn")]));
//! let agent = AgentBuilder::new(model).without_tools().build()?;
//! let (session, mut events) = agent.start(SessionOptions::new()).await?;
//! session.prompt("Check in")?;
//! while let Some(event) = events.recv().await {
//!     match event.kind {
//!         EventKind::TextDelta { text } => print!("{text}"),
//!         EventKind::TurnFinished { .. } => session.close()?,
//!         EventKind::Closed { .. } => break,
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```

mod session;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::catalog::{TOOL_CALL, TOOL_SEARCH};
use crate::engine::{Limits, SandboxExecutor, SandboxSpawner, ToolExecutor};
use crate::host_mode::HostOwned;
use crate::llm::LlmClient;
use crate::ports::{
    ExtensionBindings, ExtensionPlugins,
    context::ContextProvider,
    engine::AgentEngine,
    extensions::ExtensionTools,
    knowledge::KnowledgeProvider,
    memory::MemoryProvider,
    skills::{SkillSource, SkillStager},
    store::{FileSessionStore, SessionStore},
};
pub use session::{ExecutorOptions, OpenError, SessionOptions};

type ExecutorFactory = dyn Fn(&ExecutorOptions) -> Arc<dyn ToolExecutor> + Send + Sync;
type EngineFactory = dyn Fn() -> Arc<dyn AgentEngine> + Send + Sync;
type ContextFactory = dyn Fn() -> Box<dyn ContextProvider> + Send + Sync;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    #[error("choose sandbox, executor_factory or without_tools")]
    MissingExecution,
    #[error("{0} was configured more than once")]
    Duplicate(&'static str),
    #[error("incompatible configuration for {0}")]
    Conflict(&'static str),
    #[error("tool definitions need a nonempty name and an object input_schema")]
    InvalidTool,
    #[error("duplicate or reserved tool name: {0}")]
    ToolName(String),
    #[error("the selected engine does not support {0}")]
    Unsupported(&'static str),
}

enum Execution {
    Disabled,
    Factory(Box<ExecutorFactory>),
    Sandbox(Arc<dyn SandboxSpawner>),
}

enum Engine {
    Shared(Arc<dyn AgentEngine>),
    Factory(Box<EngineFactory>),
}

#[derive(Default)]
struct Settings {
    system: String,
    execution: Option<Execution>,
    engine: Option<Engine>,
    context: Option<Box<ContextFactory>>,
    store: Option<Arc<dyn SessionStore>>,
    skills: Option<Arc<dyn SkillSource>>,
    stager: Option<Arc<dyn SkillStager + Send + Sync>>,
    limits: Option<Limits>,
    max_turns: Option<u32>,
    owned: HostOwned,
    tools: Vec<Value>,
    callers: Vec<Value>,
    origins: HashMap<String, (String, String)>,
}

impl Settings {
    fn check_engine(&self, engine: &dyn AgentEngine) -> Result<(), BuildError> {
        let caps = engine.capabilities();
        if !engine.uses_session_services() {
            return Err(BuildError::Unsupported("session model and tool services"));
        }
        if (self.context.is_some() || self.limits.is_some()) && !caps.context {
            return Err(BuildError::Unsupported("context"));
        }
        if !self.callers.is_empty() && !caps.caller_tools {
            return Err(BuildError::Unsupported("caller tools"));
        }
        Ok(())
    }
}

/// A single-use configuration. Reuse the resulting [Agent] across sessions.
#[must_use]
pub struct AgentBuilder {
    model: Arc<dyn LlmClient>,
    settings: Settings,
    plugins: ExtensionPlugins,
    fields: HashSet<&'static str>,
    duplicate: Option<&'static str>,
}

/// Shared configuration. Each open gets its own history, event stream and executor.
pub struct Agent {
    model: Arc<dyn LlmClient>,
    settings: Settings,
    bindings: ExtensionBindings,
}

impl AgentBuilder {
    pub fn new(model: Arc<dyn LlmClient>) -> Self {
        Self {
            model,
            settings: Settings::default(),
            plugins: ExtensionPlugins::default(),
            fields: HashSet::new(),
            duplicate: None,
        }
    }

    fn register(&mut self, name: &'static str) {
        if !self.fields.insert(name) {
            self.duplicate = Some(name);
        }
    }

    pub fn system(mut self, text: impl Into<String>) -> Self {
        self.register("system");
        self.settings.system = text.into();
        self
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.register("limits");
        self.settings.limits = Some(limits);
        self
    }

    /// Model requests one prompt may make before it ends as `TurnOutcome::MaxTurns`. Without
    /// it, the engine's default (100). A host with long tasks raises it; the budget in
    /// [`Limits`] still stops a provider that keeps failing and the same round repeated. `0` counts as 1.
    pub fn max_turns(mut self, max: u32) -> Self {
        self.register("max_turns");
        self.settings.max_turns = Some(max);
        self
    }

    pub fn host_owned(mut self, owned: HostOwned) -> Self {
        self.register("host_owned");
        self.settings.owned = owned;
        self
    }

    /// Disable executor tools. Caller tools and scoped provider reads remain available.
    pub fn without_tools(mut self) -> Self {
        self.register("execution");
        self.settings.execution = Some(Execution::Disabled);
        self
    }

    /// Start a fresh lazy Sandcrab executor per session. The spawner selects the
    /// backend explicitly. Advertise the SDK tools with the deferred catalog.
    pub fn sandbox(mut self, spawner: Arc<dyn SandboxSpawner>) -> Self {
        self.register("execution");
        self.settings.execution = Some(Execution::Sandbox(spawner));
        self.settings.tools.extend(crate::tools::anthropic_tools(
            &sandcrab_sdk::tool_definitions(),
        ));
        self
    }

    /// Provide a session-local executor. This is trusted application code. Use
    /// [Self::tools] to describe the tools it can run. Mount staged skills read-only.
    pub fn executor_factory(
        mut self,
        factory: impl Fn(&ExecutorOptions) -> Arc<dyn ToolExecutor> + Send + Sync + 'static,
    ) -> Self {
        self.register("execution");
        self.settings.execution = Some(Execution::Factory(Box::new(factory)));
        self
    }

    /// Add API-shaped definitions (name, description, input_schema).
    pub fn tools(mut self, definitions: Vec<Value>) -> Self {
        self.settings.tools.extend(definitions);
        self
    }

    /// Advertise one executor tool through tool_search and tool_call.
    pub fn deferred_tool(mut self, category: impl Into<String>, definition: Value) -> Self {
        let name = definition["name"].as_str().unwrap_or_default().to_owned();
        self.settings
            .origins
            .insert(name.clone(), (category.into(), name));
        self.settings.tools.push(definition);
        self
    }

    /// Caller tools emit ToolCallWaiting. Answer through EngineHandle.
    pub fn caller_tool(mut self, definition: Value) -> Self {
        self.settings.callers.push(definition);
        self
    }

    /// Use a stateless engine that opts into supervised session steps.
    pub fn engine(mut self, engine: Arc<dyn AgentEngine>) -> Self {
        self.register("engine");
        self.settings.engine = Some(Engine::Shared(engine));
        self
    }

    /// Construct a separate engine for each session. Its capabilities are
    /// validated at open, before accessing storage or starting execution.
    pub fn engine_factory(
        mut self,
        factory: impl Fn() -> Arc<dyn AgentEngine> + Send + Sync + 'static,
    ) -> Self {
        self.register("engine");
        self.settings.engine = Some(Engine::Factory(Box::new(factory)));
        self
    }

    /// Create fresh context state for each start and resume.
    pub fn context_factory(
        mut self,
        factory: impl Fn() -> Box<dyn ContextProvider> + Send + Sync + 'static,
    ) -> Self {
        self.register("context");
        self.settings.context = Some(Box::new(factory));
        self
    }

    /// Enable journaling and resume. The default session is unsaved.
    pub fn session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.register("sessions");
        self.settings.store = Some(store);
        self
    }

    pub fn file_store(self, root: impl Into<PathBuf>) -> Self {
        self.session_store(Arc::new(FileSessionStore::new(root.into())))
    }

    pub fn skill_source(mut self, source: Arc<dyn SkillSource>) -> Self {
        self.register("skills");
        self.settings.skills = Some(source);
        self
    }

    pub fn skill_stager(mut self, stager: Arc<dyn SkillStager + Send + Sync>) -> Self {
        self.register("skill_stager");
        self.settings.stager = Some(stager);
        self
    }

    /// Offer scoped memory_recall. No automatic retention, deletion or export.
    pub fn memory_provider(mut self, provider: Arc<dyn MemoryProvider>) -> Self {
        self.register("memory");
        self.plugins.memory = Some(provider);
        self
    }

    /// Offer scoped knowledge_search and knowledge_read.
    pub fn knowledge_provider(mut self, provider: Arc<dyn KnowledgeProvider>) -> Self {
        self.register("knowledge");
        self.plugins.knowledge = Some(provider);
        self
    }

    pub fn build(self) -> Result<Agent, BuildError> {
        if let Some(field) = self.duplicate {
            return Err(BuildError::Duplicate(field));
        }
        let s = self.settings;
        let owned = s.owned;
        let execution = s.execution.as_ref().ok_or(BuildError::MissingExecution)?;
        for (field, conflict) in [
            ("isolation (ACP only)", owned.isolation),
            ("sessions", owned.sessions && s.store.is_some()),
            (
                "skills",
                owned.skills && (s.skills.is_some() || s.stager.is_some()),
            ),
            (
                "skill staging requires executor_factory",
                s.stager.is_some() && !matches!(execution, Execution::Factory(_)),
            ),
            (
                "compaction",
                owned.compaction
                    && s.limits.as_ref().is_some_and(|l| {
                        l.context.compact_at_pct > 0 && !l.context.compaction_disabled
                    }),
            ),
            (
                "tools",
                matches!(execution, Execution::Disabled) && !s.tools.is_empty(),
            ),
            ("memory", owned.memory && self.plugins.memory.is_some()),
            (
                "knowledge",
                owned.knowledge && self.plugins.knowledge.is_some(),
            ),
        ] {
            if conflict {
                return Err(BuildError::Conflict(field));
            }
        }
        let bindings = ExtensionBindings::resolve(owned, self.plugins)
            .map_err(|_| BuildError::Conflict("extensions"))?;
        if s.origins
            .keys()
            .any(|n| crate::catalog::CORE_TOOLS.contains(&n.as_str()))
        {
            return Err(BuildError::Conflict("core tools must be direct"));
        }
        let mut names = HashSet::from([TOOL_SEARCH, TOOL_CALL]);
        names.extend(ExtensionTools::names(&bindings));
        for tool in s.tools.iter().chain(&s.callers) {
            let name = tool["name"]
                .as_str()
                .filter(|n| !n.trim().is_empty())
                .ok_or(BuildError::InvalidTool)?;
            if !names.insert(name) {
                return Err(BuildError::ToolName(name.to_owned()));
            }
            if !tool["input_schema"].is_object() {
                return Err(BuildError::InvalidTool);
            }
        }
        if let Some(Engine::Shared(engine)) = &s.engine {
            s.check_engine(engine.as_ref())?;
        }
        Ok(Agent {
            model: self.model,
            settings: s,
            bindings,
        })
    }
}
