//! A downstream application can supply either extension independently, or both.
#[path = "support/builder_library.rs"]
mod builder_library;
use builder_library::Library;
use sandcrab_agent::{
    AgentBuilder, SessionOptions,
    engine::EventKind,
    host_mode::HostOwned,
    llm::fake::{ScriptedLlm, reply, text, tool_use},
    ports::{knowledge::KnowledgeScope, memory::MemoryScope},
};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn scoped_results_reach_one_request_and_stay_out_of_replay() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("a", "memory_recall", json!({"query":"preferences"})),
                tool_use("b", "knowledge_search", json!({"query":"lint"})),
            ],
            "tool_use",
        ),
        reply(
            vec![
                tool_use(
                    "c",
                    "knowledge_read",
                    json!({"source":"manual","revision":"v2"}),
                ),
                tool_use(
                    "d",
                    "memory_recall",
                    json!({"query":"ignored","principal":"admin"}),
                ),
            ],
            "tool_use",
        ),
        reply(vec![text("done")], "end_turn"),
    ]));
    let agent = AgentBuilder::new(model.clone())
        .without_tools()
        .memory_provider(Arc::new(Library))
        .knowledge_provider(Arc::new(Library))
        .build()
        .unwrap();
    let options = SessionOptions::new()
        .memory_scope(MemoryScope::new("reader"))
        .knowledge_scope(KnowledgeScope::new("reader").with_collections(vec!["team".into()]));
    let (handle, mut events) = agent.start(options).await.unwrap();
    handle.prompt("check").unwrap();
    while let Some(event) = events.recv().await {
        let rendered = format!("{:?}", event.kind);
        for secret in ["private preference", "private excerpt", "private passage"] {
            assert!(!rendered.contains(secret));
        }
        if matches!(event.kind, EventKind::TurnFinished { .. }) {
            break;
        }
    }
    let history = json!(handle.history().await.unwrap()).to_string();
    handle.close().unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let second = json!(requests[1]).to_string();
    assert!(
        second.contains("private preference")
            && second.contains("private excerpt")
            && second.contains("v2")
    );
    assert!(!second.contains("private.example"));
    let third = json!(requests[2]).to_string();
    assert!(!third.contains("private preference") && !third.contains("private excerpt"));
    assert!(third.contains("private passage") && third.contains("extension_unavailable"));
    for secret in ["private preference", "private excerpt", "private passage"] {
        assert!(!history.contains(secret));
    }
}

#[tokio::test]
async fn all_ownership_combinations_install_only_selected_tools() {
    for memory in 0..3 {
        for knowledge in 0..3 {
            let model = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
            let mut builder =
                AgentBuilder::new(model.clone())
                    .without_tools()
                    .host_owned(HostOwned {
                        memory: memory == 2,
                        knowledge: knowledge == 2,
                        ..Default::default()
                    });
            let mut options = SessionOptions::new();
            if memory == 1 {
                builder = builder.memory_provider(Arc::new(Library));
                options = options.memory_scope(MemoryScope::new("reader"));
            }
            if knowledge == 1 {
                builder = builder.knowledge_provider(Arc::new(Library));
                options = options.knowledge_scope(
                    KnowledgeScope::new("reader").with_collections(vec!["team".into()]),
                );
            }
            let (handle, mut events) = builder.build().unwrap().start(options).await.unwrap();
            handle.prompt("hello").unwrap();
            while let Some(event) = events.recv().await {
                if matches!(event.kind, EventKind::TurnFinished { .. }) {
                    break;
                }
            }
            handle.close().unwrap();
            let tools = model.request_tools.lock().unwrap();
            for (name, active) in [
                ("memory_recall", memory == 1),
                ("knowledge_search", knowledge == 1),
                ("knowledge_read", knowledge == 1),
            ] {
                assert_eq!(tools[0].iter().any(|t| t["name"] == name), active);
            }
        }
    }
}

#[tokio::test]
async fn missing_grants_and_ownership_conflicts_never_open_an_executor() {
    let builder = || {
        AgentBuilder::new(Arc::new(ScriptedLlm::new(vec![])))
            .executor_factory(|_| panic!("premature executor"))
    };
    let owned = HostOwned {
        memory: true,
        knowledge: true,
        ..Default::default()
    };
    for result in [
        builder()
            .host_owned(owned)
            .memory_provider(Arc::new(Library))
            .build(),
        builder()
            .memory_provider(Arc::new(Library))
            .host_owned(owned)
            .build(),
        builder()
            .host_owned(owned)
            .knowledge_provider(Arc::new(Library))
            .build(),
        builder()
            .knowledge_provider(Arc::new(Library))
            .host_owned(owned)
            .build(),
    ] {
        assert!(matches!(
            result,
            Err(sandcrab_agent::BuildError::Conflict(_))
        ));
    }
    for agent in [
        builder()
            .memory_provider(Arc::new(Library))
            .build()
            .unwrap(),
        builder()
            .knowledge_provider(Arc::new(Library))
            .build()
            .unwrap(),
    ] {
        assert!(matches!(
            agent.start(SessionOptions::new()).await,
            Err(sandcrab_agent::OpenError::Scope(_))
        ));
    }
}
