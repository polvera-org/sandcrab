//! What a step does: the trait a host implements, and the one type the engine ships.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;

use crate::record::RunId;
use crate::workflow::{StepDef, StepId};

/// A kind of step, registered with [`Engine::step_type`](crate::Engine::step_type) under the
/// name that a workflow's `type` uses.
#[async_trait]
pub trait StepType: Send + Sync {
    /// Checks a step (its `with`, and what it depends on) when a run is started, so that a bad
    /// workflow is refused whole.
    fn check(&self, _step: &StepDef) -> Result<(), String> {
        Ok(())
    }

    /// Does the step and returns when it has ended, however long that takes.
    ///
    /// **It must be safe to call twice with the same [`StepContext::key`].** After a restart of
    /// the host the engine calls it again for every step that was running: it must then find
    /// what it started, not start it twice.
    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError>;

    /// Stops what `run` started under the same [`StepContext::key`].
    ///
    /// The engine calls it only when the `run` future with that key has returned or was
    /// dropped. That stops what `run` does itself, not what it handed to `spawn_blocking` or
    /// to a task it spawned: such work can still start after this call, so a `run` that hands
    /// work on must make that work stop too, or find and stop it here. A dropped `run` stops
    /// at an `await`, so a `run` that never reaches one holds the cancel back, with no limit.
    /// `run` may not have started anything, and a second cancel of the same step calls this
    /// again: **it must be safe to call when there is nothing to stop.**
    async fn cancel(&self, _ctx: StepContext) {}
}

/// What a step knows when it runs. There is no templating: a step reads the run's input and
/// the outputs of its dependencies itself.
#[derive(Clone, Debug)]
pub struct StepContext {
    pub run_id: RunId,
    pub step: StepDef,
    /// 1 for the first try. The same after a restart, one more after a retry.
    pub attempt: u32,
    /// What the run was started with.
    pub input: serde_json::Value,
    /// The host's own note of who started the run.
    pub origin: Option<String>,
    /// The output of each step in `depends_on`.
    pub outputs: BTreeMap<StepId, String>,
}

impl StepContext {
    /// `{run_id}:{step_id}:{attempt}`: the idempotency key for whatever the step starts outside.
    pub fn key(&self) -> String {
        format!("{}:{}:{}", self.run_id, self.step.id, self.attempt)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// The step is done; the text is its output, passed to the steps that depend on it.
    Done(String),
    /// The step, and every step that depends on it, is skipped; the text says why.
    Skip(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepError {
    pub message: String,
}

impl StepError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// The `condition` step: is the output of an earlier step what we expect?
///
/// `with: { step: <id>, contains: <text> }` or `equals: <text>`, and `not: true` to turn it
/// around. True is done, false skips the step and so everything that depends on it. An if/else
/// is two conditions, one with `not`.
pub struct Condition;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConditionWith {
    step: StepId,
    contains: Option<String>,
    equals: Option<String>,
    #[serde(default)]
    not: bool,
}

impl ConditionWith {
    fn read(step: &StepDef) -> Result<Self, String> {
        let with: Self = serde_json::from_value(step.with.clone()).map_err(|e| e.to_string())?;
        if with.contains.is_some() == with.equals.is_some() {
            return Err("give one of `contains` and `equals`".into());
        }
        if !step.depends_on.contains(&with.step) {
            return Err(format!(
                "`depends_on` must name {}, the step it reads",
                with.step
            ));
        }
        Ok(with)
    }
}

#[async_trait]
impl StepType for Condition {
    fn check(&self, step: &StepDef) -> Result<(), String> {
        ConditionWith::read(step).map(|_| ())
    }

    async fn run(&self, ctx: StepContext) -> Result<StepOutcome, StepError> {
        let with = ConditionWith::read(&ctx.step).map_err(StepError::new)?;
        let output = ctx.outputs.get(&with.step).map_or("", String::as_str);
        let (holds, test) = match (&with.contains, &with.equals) {
            (Some(text), _) => (output.contains(text.as_str()), format!("contains {text:?}")),
            (_, Some(text)) => (output == text, format!("equals {text:?}")),
            (None, None) => unreachable!("read() refuses a condition with no test"),
        };
        Ok(if holds != with.not {
            StepOutcome::Done(String::new())
        } else {
            let not = if with.not { "not " } else { "" };
            StepOutcome::Skip(format!("the output of {} {not}{test} is false", with.step))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(with: serde_json::Value) -> StepDef {
        StepDef {
            id: StepId::new("check"),
            kind: "condition".into(),
            depends_on: vec![StepId::new("review")],
            with,
            retry: 0,
        }
    }

    async fn holds(with: serde_json::Value, output: &str) -> bool {
        let ctx = StepContext {
            run_id: RunId::new("run"),
            step: step(with),
            attempt: 1,
            input: serde_json::Value::Null,
            origin: None,
            outputs: BTreeMap::from([(StepId::new("review"), output.to_string())]),
        };
        matches!(Condition.run(ctx).await.unwrap(), StepOutcome::Done(_))
    }

    #[tokio::test]
    async fn contains_equals_and_not() {
        use serde_json::json;
        let contains = json!({ "step": "review", "contains": "VERDICT: CHANGES" });
        assert!(holds(contains.clone(), "Two bugs.\nVERDICT: CHANGES").await);
        assert!(!holds(contains, "VERDICT: APPROVE").await);

        let equals = json!({ "step": "review", "equals": "yes" });
        assert!(holds(equals.clone(), "yes").await);
        assert!(!holds(equals, "yes, but").await);

        let not = json!({ "step": "review", "contains": "CHANGES", "not": true });
        assert!(holds(not.clone(), "VERDICT: APPROVE").await);
        assert!(!holds(not, "VERDICT: CHANGES").await);
    }

    #[test]
    fn a_bad_condition_is_refused() {
        use serde_json::json;
        let refused = |with| Condition.check(&step(with)).unwrap_err();
        assert!(refused(json!({ "step": "review" })).contains("one of"));
        assert!(
            refused(json!({ "step": "review", "contains": "a", "equals": "b" })).contains("one of")
        );
        assert!(refused(json!({ "step": "build", "contains": "a" })).contains("depends_on"));
        assert!(refused(json!({ "step": "review", "matches": "a" })).contains("matches"));
        assert!(refused(json!(null)).contains("invalid type"));
        assert!(
            Condition
                .check(&step(json!({ "step": "review", "equals": "" })))
                .is_ok()
        );
    }

    #[test]
    fn the_key_names_run_step_and_attempt() {
        let ctx = StepContext {
            run_id: RunId::new("r1"),
            step: step(serde_json::Value::Null),
            attempt: 2,
            input: serde_json::Value::Null,
            origin: None,
            outputs: BTreeMap::new(),
        };
        assert_eq!(ctx.key(), "r1:check:2");
    }
}
