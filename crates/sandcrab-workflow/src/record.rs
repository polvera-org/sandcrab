//! A run of a workflow as it is stored: the states and what each step produced.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::workflow::{StepId, Workflow};

/// The id of one run of a workflow.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub(crate) fn random() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    Running,
    Done,
    Failed,
    Skipped,
    Cancelled,
}

impl StepState {
    pub const ALL: [Self; 6] = [
        Self::Waiting,
        Self::Running,
        Self::Done,
        Self::Failed,
        Self::Skipped,
        Self::Cancelled,
    ];

    /// Every change of state a step can make. The engine makes no other.
    pub fn may_become(self, next: Self) -> bool {
        use StepState::*;
        matches!(
            (self, next),
            // Every dependency is done / a dependency was skipped.
            (Waiting, Running | Skipped)
            // The step ended, or failed and is tried again.
            | (Running, Done | Skipped | Running | Failed)
            // The run or the step was cancelled.
            | (Running | Waiting, Cancelled)
            // Retry by hand.
            | (Failed | Cancelled, Waiting)
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl RunState {
    pub const ALL: [Self; 4] = [Self::Running, Self::Done, Self::Failed, Self::Cancelled];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: RunId,
    /// The graph as it was at the start; a later edit of the file changes nothing.
    pub workflow: Workflow,
    pub input: serde_json::Value,
    /// The host's own note of who started the run.
    pub origin: Option<String>,
    pub state: RunState,
    /// One per step of `workflow`, in the same order.
    pub steps: Vec<StepRecord>,
    pub created_at: String,
    pub finished_at: Option<String>,
    /// The host has reacted to the end of the run. A retry that reopens the run clears it.
    pub acknowledged: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    pub id: StepId,
    pub state: StepState,
    /// How many times the step was started. Part of the step's key.
    pub attempt: u32,
    /// What the step returned: its output when done, the reason when skipped.
    pub output: Option<String>,
    /// Why the last try failed.
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl RunRecord {
    pub fn step(&self, id: &StepId) -> Option<&StepRecord> {
        self.steps.iter().find(|step| step.id == *id)
    }

    pub(crate) fn step_mut(&mut self, id: &StepId) -> Option<&mut StepRecord> {
        self.steps.iter_mut().find(|step| step.id == *id)
    }
}

/// Which runs to list. Every field that is set narrows the list; newest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFilter {
    pub origin: Option<String>,
    /// Only runs that are still running.
    pub unfinished: bool,
    /// Only runs that have ended and that the host has not acknowledged.
    pub unacknowledged: bool,
    pub limit: Option<usize>,
}

impl RunFilter {
    /// For a store that filters in memory. `limit` is the store's to apply.
    pub fn matches(&self, run: &RunRecord) -> bool {
        let running = run.state == RunState::Running;
        self.origin
            .as_ref()
            .is_none_or(|origin| run.origin.as_ref() == Some(origin))
            && (!self.unfinished || running)
            && (!self.unacknowledged || (!running && !run.acknowledged))
    }
}

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::StepState::{self, *};

    #[test]
    fn a_step_changes_state_only_as_the_table_says() {
        let allowed = [
            (Waiting, Running),
            (Waiting, Skipped),
            (Running, Done),
            (Running, Skipped),
            (Running, Running),
            (Running, Failed),
            (Running, Cancelled),
            (Waiting, Cancelled),
            (Failed, Waiting),
            (Cancelled, Waiting),
        ];
        for from in StepState::ALL {
            for to in StepState::ALL {
                assert_eq!(
                    from.may_become(to),
                    allowed.contains(&(from, to)),
                    "{from:?} to {to:?}"
                );
            }
        }
    }

    #[test]
    fn states_read_back_from_their_text() {
        for state in StepState::ALL {
            assert_eq!(StepState::parse(state.as_str()), Some(state));
        }
        for state in super::RunState::ALL {
            assert_eq!(super::RunState::parse(state.as_str()), Some(state));
        }
        assert_eq!(StepState::parse("paused"), None);
    }
}
