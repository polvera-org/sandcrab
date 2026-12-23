//! A workflow engine: a graph of steps, a state machine, and step types and storage that a host
//! can replace. It needs no sandbox and no agent, and depends on no other Sandcrab crate.
//!
//! A [`Workflow`] is a list of steps with dependencies, read from YAML. An [`Engine`] runs it:
//! it starts every step whose dependencies are done, saves each change through a
//! [`WorkflowStore`], and after a restart of the host runs the unfinished steps again
//! ([`Engine::recover`]). What a step does is a [`StepType`], registered by name; the engine
//! ships one, `condition`.
//!
//! The file format, the rules for a step type and a worked example are in `docs/workflows.md`.

mod engine;
mod record;
#[cfg(feature = "sqlite")]
mod sqlite;
mod step;
mod store;
mod workflow;

pub use engine::{Engine, OnChange};
pub use record::{RunFilter, RunId, RunRecord, RunState, StepRecord, StepState};
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStore;
pub use step::{Condition, StepContext, StepError, StepOutcome, StepType};
pub use store::{InMemoryStore, StoreError, WorkflowStore};
pub use workflow::{StepDef, StepId, Trigger, Workflow, WorkflowError};
