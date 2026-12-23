//! Build, review, fix: the workflow of `docs/workflows.md`, with a fake agent.
//!
//! ```sh
//! cargo run -p sandcrab-workflow --example build_review
//! cargo run -p sandcrab-workflow --example build_review -- approve
//! ```
//!
//! A real host registers a step type that starts an agent's turn and waits for it. This one
//! answers at once, and its reviewer asks for changes unless the argument is `approve`.

use std::sync::Arc;

use async_trait::async_trait;
use sandcrab_workflow::{
    Engine, InMemoryStore, RunState, StepContext, StepDef, StepError, StepOutcome, StepType,
    Workflow,
};

const WORKFLOW: &str = r#"
description: Build a change, review it, and fix what the review finds.
steps:
  - id: build
    type: agent_turn
    with:
      agent: inter
      task: Build the change described in the input. Run the checks. Say what you changed.
    retry: 1
  - id: review
    type: agent_turn
    depends_on: [build]
    with:
      agent: vero
      # A block, because the text holds ": ", which ends a plain YAML value.
      task: >-
        Review the change that build describes.
        End with one line, "VERDICT: APPROVE" or "VERDICT: CHANGES".
  - id: changes-wanted
    type: condition
    depends_on: [review]
    with: { step: review, contains: "VERDICT: CHANGES" }
  - id: fix
    type: agent_turn
    depends_on: [changes-wanted, review]
    with:
      agent: inter
      task: Fix what the review found. Run the checks again.
"#;

/// Stands in for a host's "run an agent turn" step.
struct FakeAgentTurn {
    approve: bool,
}

#[async_trait]
impl StepType for FakeAgentTurn {
    fn check(&self, step: &StepDef) -> Result<(), String> {
        for key in ["agent", "task"] {
            if !step.with[key].is_string() {
                return Err(format!("`with.{key}` must be text"));
            }
        }
        Ok(())
    }

    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> {
        // A real step type sends `ctx.key()` with what it starts. Called again with the same
        // key after a restart, it finds that turn and does not start a second one.
        let agent = ctx.step.with["agent"].as_str().unwrap_or_default();
        println!("[{}] {agent}: {}", ctx.key(), ctx.step.with["task"]);
        for (step, output) in &ctx.outputs {
            println!("    from {step}: {output}");
        }
        let reply = match ctx.step.id.as_str() {
            "build" => format!(
                "Built: {}",
                ctx.input["change"].as_str().unwrap_or("the change")
            ),
            "review" if self.approve => "Reads well.\nVERDICT: APPROVE".to_string(),
            "review" => "The empty case is not handled.\nVERDICT: CHANGES".to_string(),
            _ => "Fixed the empty case.".to_string(),
        };
        Ok(StepOutcome::Done(reply))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let approve = std::env::args().nth(1).as_deref() == Some("approve");
    let (ended, mut end) = tokio::sync::mpsc::unbounded_channel();
    let engine = Engine::new(Arc::new(InMemoryStore::new()))
        .step_type("agent_turn", Arc::new(FakeAgentTurn { approve }))
        .on_change(Arc::new(move |run| {
            if run.state != RunState::Running {
                let _ = ended.send(());
            }
        }));

    let mut workflow = Workflow::from_yaml(WORKFLOW)?;
    workflow.name = "build-review".into();
    let input = serde_json::json!({ "change": "sort the list by date" });
    let id = engine
        .start(workflow, input, Some("example".into()))
        .await?;

    end.recv().await;
    let run = engine.run(&id)?.expect("the run was saved");
    println!("\nrun {:?}", run.state);
    for step in &run.steps {
        println!("  {:<15} {:?}", step.id.as_str(), step.state);
    }
    engine.acknowledge(&id)?;
    Ok(())
}
