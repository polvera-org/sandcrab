//! Runs kept in a SQLite file.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::record::{RunFilter, RunId, RunRecord, RunState, StepRecord, StepState};
use crate::store::{StoreError, WorkflowStore};
use crate::workflow::{StepId, Workflow};

/// Keeps runs in two tables of a SQLite file, `workflow_runs` and `workflow_steps`.
///
/// The tables belong to the store: it creates them when they are missing, and a host that
/// passes the path of its own database does not name them in its migrations. The store has
/// its own connection to the file.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS workflow_runs (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    definition_json TEXT NOT NULL,
    input_json TEXT NOT NULL,
    origin TEXT,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL,
    finished_at TEXT,
    acknowledged INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_steps (
    run_id TEXT NOT NULL REFERENCES workflow_runs(id) ON DELETE CASCADE,
    step_id TEXT NOT NULL,
    state TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    output TEXT,
    error TEXT,
    started_at TEXT,
    finished_at TEXT,
    PRIMARY KEY (run_id, step_id)
);
";

const RUN_COLUMNS: &str =
    "id, definition_json, input_json, origin, state, created_at, finished_at, acknowledged";

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(TABLES)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WorkflowStore for SqliteStore {
    fn save(&self, run: &RunRecord) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        // An update in place: the row keeps its place in the order of `list`.
        tx.execute(
            "INSERT INTO workflow_runs (id, name, definition_json, input_json, origin, state,
                 created_at, finished_at, acknowledged)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (id) DO UPDATE SET state = excluded.state,
                 finished_at = excluded.finished_at, acknowledged = excluded.acknowledged",
            params![
                run.id.as_str(),
                run.workflow.name,
                json(&run.workflow)?,
                json(&run.input)?,
                run.origin,
                run.state.as_str(),
                run.created_at,
                run.finished_at,
                run.acknowledged,
            ],
        )?;
        for step in &run.steps {
            tx.execute(
                "INSERT OR REPLACE INTO workflow_steps (run_id, step_id, state, attempt, output,
                     error, started_at, finished_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    run.id.as_str(),
                    step.id.as_str(),
                    step.state.as_str(),
                    step.attempt,
                    step.output,
                    step.error,
                    step.started_at,
                    step.finished_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn load(&self, id: &RunId) -> Result<Option<RunRecord>, StoreError> {
        let conn = self.conn();
        let run = conn
            .query_row(
                &format!("SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = ?1"),
                [id.as_str()],
                read_run,
            )
            .optional()?;
        run.map(|run| with_steps(&conn, run?)).transpose()
    }

    fn list(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, StoreError> {
        let conn = self.conn();
        let limit = filter
            .limit
            .map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
        let mut query = conn.prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM workflow_runs
             WHERE (?1 IS NULL OR origin = ?1)
               AND (NOT ?2 OR state = 'running')
               AND (NOT ?3 OR (state <> 'running' AND acknowledged = 0))
             ORDER BY rowid DESC LIMIT ?4"
        ))?;
        let runs = query
            .query_map(
                params![
                    filter.origin,
                    filter.unfinished,
                    filter.unacknowledged,
                    limit
                ],
                read_run,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        runs.into_iter()
            .map(|run| with_steps(&conn, run?))
            .collect()
    }
}

/// A run without its steps. The inner error is a row that this store did not write.
fn read_run(row: &Row<'_>) -> rusqlite::Result<Result<RunRecord, StoreError>> {
    let id = RunId::new(row.get::<_, String>(0)?);
    let definition: String = row.get(1)?;
    let input: String = row.get(2)?;
    let origin = row.get(3)?;
    let state: String = row.get(4)?;
    let created_at = row.get(5)?;
    let finished_at = row.get(6)?;
    let acknowledged = row.get(7)?;
    Ok((|| {
        Ok(RunRecord {
            id,
            workflow: serde_json::from_str::<Workflow>(&definition).map_err(unreadable)?,
            input: serde_json::from_str(&input).map_err(unreadable)?,
            origin,
            state: RunState::parse(&state).ok_or_else(|| unreadable(format!("state {state}")))?,
            steps: Vec::new(),
            created_at,
            finished_at,
            acknowledged,
        })
    })())
}

/// Adds the steps, in the order of the workflow.
fn with_steps(conn: &Connection, mut run: RunRecord) -> Result<RunRecord, StoreError> {
    let mut query = conn.prepare_cached(
        "SELECT step_id, state, attempt, output, error, started_at, finished_at
         FROM workflow_steps WHERE run_id = ?1",
    )?;
    let mut steps: HashMap<StepId, StepRecord> = HashMap::new();
    let mut rows = query.query([run.id.as_str()])?;
    while let Some(row) = rows.next()? {
        let id = StepId::new(row.get::<_, String>(0)?);
        let state: String = row.get(1)?;
        let step = StepRecord {
            id: id.clone(),
            state: StepState::parse(&state).ok_or_else(|| unreadable(format!("state {state}")))?,
            attempt: row.get(2)?,
            output: row.get(3)?,
            error: row.get(4)?,
            started_at: row.get(5)?,
            finished_at: row.get(6)?,
        };
        steps.insert(id, step);
    }
    for def in &run.workflow.steps {
        let step = steps
            .remove(&def.id)
            .ok_or_else(|| unreadable(format!("run {} has no row for step {}", run.id, def.id)))?;
        run.steps.push(step);
    }
    Ok(run)
}

fn json(value: &impl serde::Serialize) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|e| StoreError(e.to_string()))
}

fn unreadable(what: impl std::fmt::Display) -> StoreError {
    StoreError(format!("a stored run cannot be read: {what}"))
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self(error.to_string())
    }
}
