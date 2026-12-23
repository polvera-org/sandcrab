//! The graph: a workflow and its steps, as written in a file.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::record::RunId;
use crate::store::StoreError;

/// The most steps a workflow can have.
const MAX_STEPS: usize = 100;
/// The most automatic tries after the first. They follow each other with no pause.
const MAX_RETRY: u32 = 10;

/// The name of a step in its workflow: lowercase letters, digits, `-` and `_`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StepId(String);

impl StepId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StepId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What starts a workflow. Only a start by hand exists; the key is reserved so that a file
/// that asks for a schedule is refused, not silently left unrun.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Manual,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    /// A host that reads `workflows/<name>.yaml` sets it from the file's name.
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub on: Trigger,
    pub steps: Vec<StepDef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDef {
    pub id: StepId,
    /// `type` in the file: the name of a registered step type.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub depends_on: Vec<StepId>,
    /// The step type's own settings.
    #[serde(default)]
    pub with: serde_json::Value,
    /// Automatic tries after the first, at most 10.
    #[serde(default)]
    pub retry: u32,
}

impl Workflow {
    /// Parses and checks a workflow. Unknown keys are refused.
    pub fn from_yaml(text: &str) -> Result<Self, WorkflowError> {
        let invalid = |error: serde_yaml::Error| {
            let mut message = error.to_string();
            // The parser's words for a plain value that holds ": ".
            if message.contains("mapping values are not allowed") {
                message.push_str(
                    ". A plain value cannot hold \": \": put the text in quotes, or in a block \
                     that starts with `>-`",
                );
            }
            WorkflowError::Invalid(message)
        };
        let workflow: Self = serde_yaml::from_str(text).map_err(invalid)?;
        // `with` is read as JSON, where the last of two equal keys wins without a word. Read
        // as YAML, a key given twice is refused.
        serde_yaml::from_str::<serde_yaml::Value>(text).map_err(invalid)?;
        workflow.check()?;
        Ok(workflow)
    }

    /// Checks the graph: 1 to 100 steps, ids that are well formed and unique, at most 10
    /// retries, dependencies that exist, no cycle. [`Engine::start`](crate::Engine::start)
    /// calls it, so a workflow that was built in code or read from JSON is checked too.
    pub fn check(&self) -> Result<(), WorkflowError> {
        let invalid = |message: String| Err(WorkflowError::Invalid(message));
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS {
            return invalid(format!(
                "a workflow has 1 to {MAX_STEPS} steps, this one has {}",
                self.steps.len()
            ));
        }
        let mut ids = HashSet::new();
        for step in &self.steps {
            let id = step.id.as_str();
            let well_formed = !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                });
            if !well_formed {
                return invalid(format!(
                    "step id {id:?}: use lowercase letters, digits, - and _"
                ));
            }
            if !ids.insert(&step.id) {
                return invalid(format!("two steps are named {id}"));
            }
            if step.retry > MAX_RETRY {
                return invalid(format!(
                    "step {id}: `retry` is at most {MAX_RETRY}, not {}",
                    step.retry
                ));
            }
        }
        for step in &self.steps {
            if let Some(unknown) = step.depends_on.iter().find(|dep| !ids.contains(dep)) {
                return invalid(format!(
                    "step {} depends on {unknown}, which does not exist",
                    step.id
                ));
            }
        }
        // A step can be placed when all its dependencies are. What can never be placed is in a cycle.
        let mut placed: HashSet<&StepId> = HashSet::new();
        loop {
            let before = placed.len();
            for step in &self.steps {
                if step.depends_on.iter().all(|dep| placed.contains(dep)) {
                    placed.insert(&step.id);
                }
            }
            if placed.len() == before {
                break;
            }
        }
        if let Some(step) = self.steps.iter().find(|step| !placed.contains(&step.id)) {
            // That step may only come after a cycle. Each step that is not placed depends on
            // another one, so that many moves along them end inside the cycle.
            let mut on_cycle = &step.id;
            for _ in 0..self.steps.len() {
                let unplaced = |dep: &&StepId| !placed.contains(*dep);
                if let Some(dep) = self
                    .step(on_cycle)
                    .and_then(|s| s.depends_on.iter().find(unplaced))
                {
                    on_cycle = dep;
                }
            }
            return invalid(format!("step {on_cycle} depends on itself through a cycle"));
        }
        Ok(())
    }

    pub fn step(&self, id: &StepId) -> Option<&StepDef> {
        self.steps.iter().find(|step| step.id == *id)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("invalid workflow: {0}")]
    Invalid(String),
    #[error("step {step}: no step type named {kind} is registered")]
    UnknownStepType { step: StepId, kind: String },
    #[error("step {step}: {message}")]
    BadStep { step: StepId, message: String },
    #[error("workflow run {0} not found")]
    RunNotFound(RunId),
    #[error("step {0} not found")]
    StepNotFound(StepId),
    #[error("step {0} has not failed and was not cancelled, so it cannot be retried")]
    NotRetryable(StepId),
    #[error("workflow run {0} is still running")]
    StillRunning(RunId),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_REVIEW: &str = r#"
description: Build a change, review it, and fix what the review finds.
steps:
  - id: build
    type: agent_turn
    with:
      agent: inter
      task: Build the change described in the input.
    retry: 1
  - id: review
    type: agent_turn
    depends_on: [build]
    with: { agent: vero, task: Review the change. }
  - id: changes-wanted
    type: condition
    depends_on: [review]
    with: { step: review, contains: "VERDICT: CHANGES" }
  - id: fix
    type: agent_turn
    depends_on: [changes-wanted, review]
    with: { agent: inter, task: Fix what the review found. }
"#;

    fn refused(text: &str) -> String {
        match Workflow::from_yaml(text) {
            Err(WorkflowError::Invalid(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn steps(n: usize) -> String {
        let mut text = String::from("steps:\n");
        for i in 0..n {
            text.push_str(&format!("  - {{ id: s{i}, type: t }}\n"));
        }
        text
    }

    #[test]
    fn reads_the_documented_file() {
        let workflow = Workflow::from_yaml(BUILD_REVIEW).unwrap();
        assert_eq!(workflow.on, Trigger::Manual);
        assert_eq!(workflow.steps.len(), 4);
        let build = &workflow.steps[0];
        assert_eq!((build.kind.as_str(), build.retry), ("agent_turn", 1));
        assert_eq!(build.with["agent"], "inter");
        let fix = &workflow.steps[3];
        assert_eq!(
            fix.depends_on,
            [StepId::new("changes-wanted"), StepId::new("review")]
        );
        assert_eq!(workflow.steps[1].retry, 0);
    }

    #[test]
    fn a_workflow_survives_json() {
        let workflow = Workflow::from_yaml(BUILD_REVIEW).unwrap();
        let json = serde_json::to_string(&workflow).unwrap();
        assert_eq!(serde_json::from_str::<Workflow>(&json).unwrap(), workflow);
    }

    #[test]
    fn on_is_manual_or_absent() {
        assert!(Workflow::from_yaml("on: manual\nsteps: [{ id: a, type: t }]").is_ok());
        assert!(refused("on: schedule\nsteps: [{ id: a, type: t }]").contains("schedule"));
        // Any other shape too: `refused` panics on a file that is accepted.
        refused("on: { schedule: daily }\nsteps: [{ id: a, type: t }]");
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(refused("timeout: 5\nsteps: [{ id: a, type: t }]").contains("timeout"));
        assert!(refused("steps: [{ id: a, type: t, needs: [b] }]").contains("needs"));
    }

    #[test]
    fn a_plain_value_with_a_colon_says_how_to_fix_it() {
        let message = refused(
            "steps:\n  - id: a\n    type: t\n    with:\n      task: End with \"VERDICT: APPROVE\".\n",
        );
        assert!(message.contains("line 5"), "{message}");
        assert!(message.contains("in quotes"), "{message}");
    }

    #[test]
    fn a_key_given_twice_is_refused() {
        refused("steps: [{ id: a, type: t, type: u }]");
        let message = refused("steps: [{ id: a, type: t, with: { task: one, task: two } }]");
        assert!(message.contains("duplicate"), "{message}");
    }

    #[test]
    fn the_graph_is_checked() {
        assert!(refused("steps: []").contains("1 to 100"));
        assert!(Workflow::from_yaml(&steps(100)).is_ok());
        assert!(refused(&steps(101)).contains("101"));
        assert!(refused("steps: [{ id: a, type: t }, { id: a, type: t }]").contains("named a"));
        assert!(refused("steps: [{ id: 'a:b', type: t }]").contains("lowercase"));
        assert!(refused("steps: [{ id: a, type: t, depends_on: [b] }]").contains("does not exist"));
        assert!(refused("steps: [{ id: a, type: t, depends_on: [a] }]").contains("cycle"));
        assert!(
            refused(
                "steps: [{ id: a, type: t, depends_on: [c] }, { id: b, type: t, depends_on: [a] }, \
                 { id: c, type: t, depends_on: [b] }]"
            )
            .contains("cycle")
        );
        // The step that is named is in the cycle, not only behind it.
        let behind = refused(
            "steps: [{ id: c, type: t, depends_on: [a] }, { id: a, type: t, depends_on: [b] }, \
             { id: b, type: t, depends_on: [a] }]",
        );
        assert!(!behind.contains("step c"), "{behind}");
        assert!(Workflow::from_yaml("steps: [{ id: a, type: t, retry: 10 }]").is_ok());
        assert!(refused("steps: [{ id: a, type: t, retry: 11 }]").contains("at most 10"));
        // A step may come before what it depends on.
        assert!(
            Workflow::from_yaml("steps: [{ id: a, type: t, depends_on: [b] }, { id: b, type: t }]")
                .is_ok()
        );
    }
}
