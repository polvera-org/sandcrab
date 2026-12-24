//! Black-box session assembly, including failed opens and concurrent callers.
use sandcrab_agent::{
    AgentBuilder, BuildError, OpenError, SessionOptions,
    engine::{EngineHandle, EventKind, Events, Limits, TurnOutcome, exec::fake::FakeExecutor},
    host_mode::HostOwned,
    llm::fake::{ScriptedLlm, reply, text, tool_use},
    ports::{
        skills::{
            FakeSkillSource, SkillCatalog, SkillEntry, SkillId, SkillStager, StagedMount,
            StagedSkills,
        },
        store::{MemorySessionStore, SessionStore},
    },
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

fn tool(name: &str) -> Value {
    json!({"name":name,"description":"test","input_schema":{"type":"object"}})
}

fn builder() -> AgentBuilder {
    AgentBuilder::new(Arc::new(ScriptedLlm::new(vec![])))
}

async fn next(events: &mut Events) -> EventKind {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap()
        .kind
}

async fn finish(events: &mut Events) {
    loop {
        if let EventKind::TurnFinished { outcome, .. } = next(events).await {
            assert!(matches!(outcome, TurnOutcome::Done), "{outcome:?}");
            return;
        }
    }
}

async fn close(handle: EngineHandle, events: &mut Events) {
    handle.close().unwrap();
    while !matches!(next(events).await, EventKind::Closed { .. }) {}
}

#[test]
fn conflicts_are_refused_before_opening_resources() {
    let owned = HostOwned {
        sessions: true,
        skills: true,
        compaction: true,
        ..Default::default()
    };
    assert!(matches!(
        builder().build(),
        Err(BuildError::MissingExecution)
    ));
    assert!(matches!(
        builder()
            .without_tools()
            .executor_factory(|_| panic!())
            .build(),
        Err(BuildError::Duplicate("execution"))
    ));
    for result in [
        builder()
            .without_tools()
            .host_owned(owned)
            .file_store("unused")
            .build(),
        builder()
            .file_store("unused")
            .host_owned(owned)
            .without_tools()
            .build(),
        builder()
            .without_tools()
            .host_owned(owned)
            .skill_source(Arc::new(FakeSkillSource::default()))
            .build(),
        builder()
            .without_tools()
            .limits(Limits::default())
            .host_owned(owned)
            .build(),
        builder()
            .without_tools()
            .host_owned(HostOwned::HOST_SANDBOX)
            .build(),
        builder()
            .without_tools()
            .tools(vec![tool("unsafe")])
            .build(),
    ] {
        assert!(matches!(result, Err(BuildError::Conflict(_))));
    }
    for name in ["tool_search", "tool_call", "lookup"] {
        assert!(matches!(
            builder()
                .executor_factory(|_| panic!())
                .deferred_tool("docs", tool("lookup"))
                .caller_tool(tool(name))
                .build(),
            Err(BuildError::ToolName(_))
        ));
    }
}

#[tokio::test]
async fn reusable_agent_isolates_executors_and_reauthorizes_locked_history() {
    let model = Arc::new(ScriptedLlm::new(vec![reply(
        vec![text("answer")],
        "end_turn",
    )]));
    let store = Arc::new(MemorySessionStore::new());
    let opened = Arc::new(Mutex::new(Vec::new()));
    let record = opened.clone();
    let agent = AgentBuilder::new(model)
        .session_store(store.clone())
        .executor_factory(move |options| {
            let executor = Arc::new(FakeExecutor::new());
            record
                .lock()
                .unwrap()
                .push((options.session_id.clone(), executor.clone()));
            executor
        })
        .build()
        .unwrap();
    let (first, second) = tokio::join!(
        agent.start(SessionOptions::new().scope("team-a")),
        agent.start(SessionOptions::new().scope("team-b"))
    );
    let (first, mut one) = first.unwrap();
    let (second, mut two) = second.unwrap();
    let id = first.session().to_owned();
    assert_ne!(id, second.session());
    first.prompt("private question").unwrap();
    finish(&mut one).await;
    let history = first.history().await.unwrap();
    assert!(second.history().await.unwrap().is_empty());
    let grants = || SessionOptions::new().scope("team-a").authorize_resume(&id);
    assert!(matches!(
        agent.resume(&id, grants()).await,
        Err(OpenError::Store(_))
    ));
    close(first, &mut one).await;
    for (session, executor) in opened.lock().unwrap().iter() {
        assert_eq!(executor.is_closed(), *session == id);
    }
    close(second, &mut two).await;
    assert!(matches!(
        agent.resume(&id, SessionOptions::new()).await,
        Err(OpenError::Unauthorized)
    ));
    assert!(matches!(
        agent.resume(&id, grants().scope("team-b")).await,
        Err(OpenError::Incompatible)
    ));
    assert_eq!(opened.lock().unwrap().len(), 2);
    let (resumed, mut events) = agent.resume(&id, grants()).await.unwrap();
    assert_eq!(resumed.history().await.unwrap(), history);
    close(resumed, &mut events).await;
    assert_eq!(store.load(&id).unwrap().turns, 1);
}

struct Stager(AtomicUsize);
impl SkillStager for Stager {
    fn stage(&self, catalog: &SkillCatalog) -> StagedSkills {
        let mut catalog = catalog.clone();
        if self.0.load(Ordering::SeqCst) == 0 {
            catalog.entries[0].revision = "wrong".into();
        }
        StagedSkills {
            catalog,
            mount: Some(StagedMount {
                workspace: "team".into(),
                guest_path: "/skills".into(),
            }),
            diagnostics: vec![],
        }
    }
    fn release(&self, mount: &StagedMount) {
        assert_eq!(mount.workspace, "team");
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn staging_validates_revision_and_releases_failed_and_successful_mounts() {
    let source = FakeSkillSource::new(SkillCatalog {
        entries: vec![SkillEntry {
            id: SkillId::new("1"),
            name: "review".into(),
            description: "Team review policy".into(),
            guest_path: "/skills/review/SKILL.md".into(),
            revision: "v1".into(),
        }],
        diagnostics: vec!["hidden host path".into()],
    });
    let stager = Arc::new(Stager(AtomicUsize::new(0)));
    let model = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let agent = AgentBuilder::new(model.clone())
        .executor_factory(|options| {
            assert_eq!(options.skill_mount.as_ref().unwrap().workspace, "team");
            Arc::new(FakeExecutor::new())
        })
        .skill_source(Arc::new(source))
        .skill_stager(stager.clone())
        .build()
        .unwrap();
    assert!(matches!(
        agent.start(SessionOptions::new()).await,
        Err(OpenError::Scope(_))
    ));
    assert_eq!(stager.0.load(Ordering::SeqCst), 1);
    let (handle, mut events) = agent.start(SessionOptions::new()).await.unwrap();
    handle.prompt("review").unwrap();
    finish(&mut events).await;
    let input = json!(model.requests()).to_string();
    assert!(input.contains("/skills/review/SKILL.md"));
    assert!(!input.contains("hidden host path"));
    close(handle, &mut events).await;
    assert_eq!(stager.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn deferred_caller_and_unregistered_tools_take_separate_paths() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("a", "lookup", json!({})),
                tool_use("b", "tool_call", json!({"name":"review","arguments":{}})),
                tool_use("c", "unknown", json!({})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let local = exec.clone();
    let agent = AgentBuilder::new(model)
        .executor_factory(move |_| local.clone())
        .deferred_tool("team", tool("review"))
        .caller_tool(tool("lookup"))
        .build()
        .unwrap();
    let (handle, mut events) = agent.start(SessionOptions::new()).await.unwrap();
    handle.prompt("review").unwrap();
    loop {
        if let EventKind::ToolCallWaiting { id, .. } = next(&mut events).await {
            assert_eq!(id, "a");
            handle
                .submit_tool_result(id, json!("approved"), false)
                .unwrap();
            break;
        }
    }
    finish(&mut events).await;
    assert_eq!(exec.calls(), vec![("review".into(), json!({}))]);
    assert!(
        json!(handle.history().await.unwrap())
            .to_string()
            .contains("unknown_tool")
    );
    close(handle, &mut events).await;
}

#[tokio::test]
async fn sandbox_choice_is_lazy_and_registers_the_native_catalog() {
    struct NoSpawn;
    #[async_trait::async_trait]
    impl sandcrab_agent::engine::SandboxSpawner for NoSpawn {
        async fn spawn(&self) -> Result<sandcrab_sdk::Sandbox, String> {
            panic!("a text-only turn never needs the sandbox")
        }
    }
    let model = Arc::new(ScriptedLlm::new(vec![reply(
        vec![text("hello")],
        "end_turn",
    )]));
    let agent = AgentBuilder::new(model.clone())
        .sandbox(Arc::new(NoSpawn))
        .build()
        .unwrap();
    let (handle, mut events) = agent.start(SessionOptions::new()).await.unwrap();
    handle.prompt("hello").unwrap();
    finish(&mut events).await;
    close(handle, &mut events).await;
    let calls = model.request_tools.lock().unwrap();
    for expected in ["file_read", "bash", "tool_call", "tool_search"] {
        assert!(calls[0].iter().any(|tool| tool["name"] == expected));
    }
}

#[tokio::test]
async fn the_host_sets_how_many_model_requests_a_prompt_may_make() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("a", "unknown", json!({}))], "tool_use"),
        reply(vec![tool_use("b", "unknown", json!({}))], "tool_use"),
        reply(vec![text("never asked for")], "end_turn"),
    ]));
    let agent = AgentBuilder::new(model)
        .executor_factory(|_| Arc::new(FakeExecutor::new()))
        .max_turns(2)
        .build()
        .unwrap();
    let (handle, mut events) = agent.start(SessionOptions::new()).await.unwrap();
    handle.prompt("go").unwrap();
    loop {
        if let EventKind::TurnFinished { outcome, .. } = next(&mut events).await {
            assert!(matches!(outcome, TurnOutcome::MaxTurns), "{outcome:?}");
            break;
        }
    }
    close(handle, &mut events).await;
}
