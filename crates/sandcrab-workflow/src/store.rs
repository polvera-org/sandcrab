//! Where runs are kept. A host can bring its own store.

use std::sync::{Mutex, PoisonError};

use crate::record::{RunFilter, RunId, RunRecord};

/// Keeps runs. Each call is one small transaction. The engine saves one run at a time, but
/// `load` and `list` can be called while a `save` runs: a store must allow that.
pub trait WorkflowStore: Send + Sync {
    /// Writes the run and all its steps in one transaction, new or not.
    fn save(&self, run: &RunRecord) -> Result<(), StoreError>;
    fn load(&self, id: &RunId) -> Result<Option<RunRecord>, StoreError>;
    /// The runs that [`RunFilter::matches`], newest first, at most `filter.limit`.
    fn list(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, StoreError>;
}

#[derive(Debug, thiserror::Error)]
#[error("workflow store: {0}")]
pub struct StoreError(pub String);

/// Keeps runs in memory: for tests, and for a host that does not need them after a restart.
#[derive(Default)]
pub struct InMemoryStore {
    /// Oldest first.
    runs: Mutex<Vec<RunRecord>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl WorkflowStore for InMemoryStore {
    fn save(&self, run: &RunRecord) -> Result<(), StoreError> {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        match runs.iter_mut().find(|known| known.id == run.id) {
            Some(known) => *known = run.clone(),
            None => runs.push(run.clone()),
        }
        Ok(())
    }

    fn load(&self, id: &RunId) -> Result<Option<RunRecord>, StoreError> {
        let runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(runs.iter().find(|run| run.id == *id).cloned())
    }

    fn list(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, StoreError> {
        let runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(runs
            .iter()
            .rev()
            .filter(|run| filter.matches(run))
            .take(filter.limit.unwrap_or(usize::MAX))
            .cloned()
            .collect())
    }
}
