//! Run with `cargo run -p sandcrab-agent --example memory_provider`.
//! Both the model and the read-only preference service run offline.
use async_trait::async_trait;
use sandcrab_agent::{
    AgentBuilder, SessionOptions,
    engine::{CancelToken, EventKind},
    llm::fake::{ScriptedLlm, reply, text, tool_use},
    ports::{
        QueryBudget,
        memory::{MemoryError, MemoryHit, MemoryId, MemoryProvider, MemoryScope},
    },
};
use serde_json::json;
use std::sync::Arc;

struct Preferences;

#[async_trait]
impl MemoryProvider for Preferences {
    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        budget: QueryBudget,
        _cancel: CancelToken,
    ) -> Result<Vec<MemoryHit>, MemoryError> {
        if scope.principal != "demo" || !scope.collections.iter().any(|c| c == "settings") {
            return Err(MemoryError::Denied);
        }
        if query != "test runner" || budget.max_items == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![MemoryHit::new(
            MemoryId::new("runner"),
            "Use cargo nextest",
            budget,
        )])
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use(
                "lookup",
                "memory_recall",
                json!({"query":"test runner"}),
            )],
            "tool_use",
        ),
        reply(vec![text("Try cargo nextest.")], "end_turn"),
    ]));
    let agent = AgentBuilder::new(model.clone())
        .without_tools()
        .memory_provider(Arc::new(Preferences))
        .build()?;
    let scope = MemoryScope::new("demo").with_collections(vec!["settings".into()]);
    let (handle, mut events) = agent
        .start(SessionOptions::new().memory_scope(scope))
        .await?;
    handle.prompt("How should I run tests?")?;
    while let Some(event) = events.recv().await {
        if matches!(event.kind, EventKind::TurnFinished { .. }) {
            break;
        }
    }
    handle.close()?;
    let requests = model.requests();
    assert!(json!(requests[1]).to_string().contains("Use cargo nextest"));
    println!("The model received the user's test runner preference.");
    Ok(())
}
