//! Run with `cargo run -p sandcrab-agent --example review_session`.
//!
//! A code-review application embedding the agent. Everything is offline and synthetic:
//! `ScriptedLlm` stands in for the model, the application answers its own `issue_lookup`
//! caller tool with made-up issue data, and `MemorySessionStore` keeps the journal in this
//! process only. No sandbox is started ([`AgentBuilder::without_tools`]), no provider
//! account is used and nothing touches the network.
//!
//! The simulated calls are the two model requests and the issue lookup. The builder,
//! session, engine, caller wait and resume path are the real library code.

use sandcrab_agent::{
    AgentBuilder, SessionOptions,
    engine::{EngineHandle, EventKind, Events, TurnOutcome},
    llm::fake::{ScriptedLlm, reply, text, tool_use},
    ports::store::{MemorySessionStore, SessionStore},
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// A stuck caller loop must fail visibly instead of hanging the example.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// The application's stable authorization boundary: the same value on start and resume.
const SCOPE: &str = "review-app:tenant-a:reviewer";

fn issue_lookup_tool() -> Value {
    json!({
        "name": "issue_lookup",
        "description": "Read one issue from the review application's tracker.",
        "input_schema": {
            "type": "object",
            "properties": { "issue": { "type": "integer" } },
            "required": ["issue"]
        }
    })
}

async fn next(events: &mut Events) -> EventKind {
    tokio::time::timeout(STEP_TIMEOUT, events.recv())
        .await
        .expect("timed out waiting for an engine event: the caller loop is stuck")
        .expect("the event stream ended before the session closed")
        .kind
}

/// Consume one turn: answer every caller wait with its exact call id, validating the tool
/// name and input, and return how many `issue_lookup` calls were answered.
async fn run_turn(handle: &EngineHandle, events: &mut Events) -> usize {
    let mut lookups = 0;
    loop {
        match next(events).await {
            EventKind::ToolCallWaiting { id, name, input } => {
                if name != "issue_lookup" {
                    // Answer with an error rather than leaving the engine waiting.
                    handle
                        .submit_tool_result(
                            &id,
                            json!({"error": format!("unexpected tool `{name}`")}),
                            true,
                        )
                        .expect("the session is still open");
                    continue;
                }
                let issue = input["issue"].as_u64();
                let (output, is_error) = match issue {
                    Some(151) => (
                        json!({
                            "issue": 151,
                            "title": "Review policy versioning",
                            "state": "open",
                            "policy": "Two reviewers approve; security changes need one more.",
                        }),
                        false,
                    ),
                    Some(n) => (json!({"error": format!("unknown issue {n}")}), true),
                    None => (
                        json!({"error": "issue_lookup needs an integer `issue`"}),
                        true,
                    ),
                };
                handle
                    .submit_tool_result(&id, output, is_error)
                    .expect("the session is still open");
                lookups += 1;
            }
            EventKind::TurnFinished { outcome, .. } => {
                assert_eq!(outcome, TurnOutcome::Done, "the turn failed: {outcome:?}");
                return lookups;
            }
            EventKind::Error { message } => panic!("engine error: {message}"),
            _ => {}
        }
    }
}

async fn close_and_wait(handle: &EngineHandle, events: &mut Events) {
    handle.close().expect("the session is still open");
    loop {
        match next(events).await {
            EventKind::Closed { .. } => return,
            EventKind::Error { message } => panic!("engine error while closing: {message}"),
            _ => {}
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Two replies for the first turn (a lookup, then the recommendation) and one for the
    // resumed turn, which must not need another lookup.
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("call-1", "issue_lookup", json!({"issue": 151}))],
            "tool_use",
        ),
        reply(
            vec![text(
                "Issue 151 is open and needs two approvals. Recommendation: request changes \
                 until the second approval is recorded.",
            )],
            "end_turn",
        ),
        reply(
            vec![text(
                "Resumed with the earlier context: issue 151 is still open, so keep requesting \
                 changes.",
            )],
            "end_turn",
        ),
    ]));
    let store = Arc::new(MemorySessionStore::new());
    let agent = AgentBuilder::new(model)
        .system(
            "You review changes. Check the linked issue, apply the team review policy and \
             recommend an action.",
        )
        .without_tools()
        .caller_tool(issue_lookup_tool())
        .session_store(store.clone())
        .build()?;

    // Start: one build, one stable application scope.
    let (handle, mut events) = agent.start(SessionOptions::new().scope(SCOPE)).await?;
    let id = handle.session().to_owned();
    handle.prompt("Review PR 42 against the policy and check issue 151.")?;
    let lookups = run_turn(&handle, &mut events).await;
    assert_eq!(
        lookups, 1,
        "the application answers exactly one caller lookup"
    );
    let history = handle.history().await?;
    assert!(
        json!(history).to_string().contains("two approvals"),
        "the caller's answer reached the conversation"
    );
    close_and_wait(&handle, &mut events).await;

    // The host checks its own access to the saved id before authorizing a resume.
    // `MemorySessionStore` lives in this process only: this proves the resume path, not
    // durability across a process exit.
    let saved = store.summarize(&id)?;
    assert_eq!(saved.id, id);
    assert_eq!(saved.turns, 1);

    // Resume: same scope, explicit authorization for this exact id.
    let (resumed, mut resumed_events) = agent
        .resume(
            &id,
            SessionOptions::new().scope(SCOPE).authorize_resume(&id),
        )
        .await?;
    assert_eq!(
        resumed.history().await?,
        history,
        "the earlier conversation is restored"
    );
    resumed.prompt("Restate the recommendation for the reviewer.")?;
    let lookups = run_turn(&resumed, &mut resumed_events).await;
    assert_eq!(lookups, 0, "the resumed turn reuses the earlier lookup");
    close_and_wait(&resumed, &mut resumed_events).await;

    // Cancellation is covered by an executable offline test:
    // `cargo test -p sandcrab-agent --test engine cancel`
    // (`EngineHandle::cancel`, e.g. cancel_or_close_ends_the_wait_for_a_caller_answer_at_once).

    println!("session {id}: first turn answered one caller lookup; the resumed turn reused it.");
    Ok(())
}
