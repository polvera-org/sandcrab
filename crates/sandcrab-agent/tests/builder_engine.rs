//! Downstream engine composition, using public APIs only.
#[path = "support/builder_library.rs"]
mod builder_library;
use builder_library::Library;
use futures_util::future::BoxFuture;
use sandcrab_agent::engine::{ContextUsage, EventKind, TurnOutcome, exec::fake::FakeExecutor};
use sandcrab_agent::llm::{
    Usage,
    fake::{ScriptedLlm, reply, text, tool_use},
};
use sandcrab_agent::ports::{
    context::{AppendedGroup, ContextProvider, PrepareRequest, Prepared},
    engine::{AgentEngine, EngineCapabilities, TurnCx, TurnResult},
    knowledge::KnowledgeScope,
    memory::MemoryScope,
    skills::{FakeSkillSource, SkillCatalog, SkillEntry, SkillId},
    store::{MemorySessionStore, SessionStore},
};
use sandcrab_agent::{AgentBuilder, SessionOptions};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct ReviewEngine(AtomicUsize);
impl AgentEngine for ReviewEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            context: true,
            ..Default::default()
        }
    }
    fn uses_session_services(&self) -> bool {
        true
    }
    fn run_turn<'a>(&'a self, cx: &'a mut TurnCx<'_>) -> BoxFuture<'a, TurnResult> {
        Box::pin(async move {
            loop {
                self.0.fetch_add(1, Ordering::Relaxed);
                if let Some(result) = cx.step().await {
                    return result;
                }
                assert_eq!(cx.step_history().unwrap().len(), 3);
            }
        })
    }
}

/// A visible change to the outgoing model view only.
struct ReviewContext;
impl ContextProvider for ReviewContext {
    fn on_append(&mut self, _: AppendedGroup<'_>) {}
    fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared {
        let mut messages = req.history.to_vec();
        messages.push(json!({"role":"user","content":"review policy"}));
        Prepared::View(messages)
    }
    fn on_usage(&mut self, _: &str, _: &Usage, _: Option<usize>) {}
    fn on_commit(&mut self, _: u64) {}
    fn estimate(&self, history: &[Value]) -> u64 {
        history.len() as u64
    }
    fn reset(&mut self) {}
    fn close(&mut self) {}
    fn usage(&self, history: &[Value], _: &str, _: Option<u64>) -> ContextUsage {
        ContextUsage {
            used: self.estimate(history),
            window: 128000,
        }
    }
    fn result_cap(&self, _: u64, _: u64, _: usize) -> usize {
        4096
    }
}

#[tokio::test]
async fn an_external_engine_can_use_the_sessions_model_context_executor_and_store() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("call", "bash", json!({"command":"echo hi"})),
                tool_use("prefs", "memory_recall", json!({"query":"preferences"})),
                tool_use("docs", "knowledge_search", json!({"query":"lint"})),
            ],
            "tool_use",
        ),
        reply(vec![text("done")], "end_turn"),
    ]));
    let executor = Arc::new(FakeExecutor::new());
    let factory = executor.clone();
    let store = Arc::new(MemorySessionStore::new());
    let engine = Arc::new(ReviewEngine(AtomicUsize::new(0)));
    let source = FakeSkillSource::new(SkillCatalog {
        entries: vec![SkillEntry {
            id: SkillId::new("team"),
            name: "review".into(),
            description: "Review with the team guide".into(),
            guest_path: "/review/SKILL.md".into(),
            revision: "1".into(),
        }],
        diagnostics: vec![],
    });
    let agent = AgentBuilder::new(model.clone())
        .skill_source(Arc::new(source))
        .memory_provider(Arc::new(Library))
        .knowledge_provider(Arc::new(Library))
        .executor_factory(move |_| factory.clone())
        .tools(vec![json!({"name":"bash","description":"Shell","input_schema":{"type":"object","properties":{"command":{"type":"string"}}}})])
        .engine(engine.clone())
        .context_factory(|| Box::new(ReviewContext))
        .session_store(store.clone())
        .build().unwrap();
    let (handle, mut events) = agent
        .start(
            SessionOptions::new()
                .memory_scope(MemoryScope::new("reader"))
                .knowledge_scope(
                    KnowledgeScope::new("reader").with_collections(vec!["team".into()]),
                ),
        )
        .await
        .unwrap();
    handle.prompt("run").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let EventKind::TurnFinished { outcome, .. } = events.recv().await.unwrap().kind {
                assert!(matches!(outcome, TurnOutcome::Done), "{outcome:?}");
                break;
            }
        }
    })
    .await
    .unwrap();
    let history = handle.history().await.unwrap();
    handle.close().unwrap();
    assert_eq!(engine.0.load(Ordering::Relaxed), 2);
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(model.requests().len(), 2);
    let second = json!(model.requests()[1]).to_string();
    for expected in ["/review/SKILL.md", "private preference", "private excerpt"] {
        assert!(second.contains(expected), "missing {expected}");
    }
    for request in model.requests() {
        assert_eq!(request.last().unwrap()["content"], "review policy");
    }
    assert_eq!(history.len(), 4);
    assert!(!json!(history).to_string().contains("private preference"));
    assert_eq!(
        store.load(&store.list().unwrap()[0].id).unwrap().messages,
        history
    );
}

struct UnsupportedEngine {
    supervised: bool,
}

impl AgentEngine for UnsupportedEngine {
    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities::NONE
    }
    fn uses_session_services(&self) -> bool {
        self.supervised
    }
    fn run_turn<'a>(&'a self, _: &'a mut TurnCx<'_>) -> BoxFuture<'a, TurnResult> {
        panic!("must reject unsupported configuration before running")
    }
}

#[test]
fn missing_engine_capabilities_fail_before_factories_run() {
    use sandcrab_agent::BuildError;
    let builder = |supervised| {
        AgentBuilder::new(Arc::new(ScriptedLlm::new(vec![])))
            .executor_factory(|_| panic!("execution is premature"))
            .engine(Arc::new(UnsupportedEngine { supervised }))
    };
    assert!(matches!(
        builder(false).build(),
        Err(BuildError::Unsupported(_))
    ));
    assert!(matches!(
        builder(true)
            .context_factory(|| panic!("context is premature"))
            .build(),
        Err(BuildError::Unsupported("context"))
    ));
    assert!(matches!(
        builder(true)
            .caller_tool(json!({"name":"lookup","input_schema":{"type":"object"}}))
            .build(),
        Err(BuildError::Unsupported("caller tools"))
    ));
}
