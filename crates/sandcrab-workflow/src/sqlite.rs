//! Runs kept in a SQLite file.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::record::{RunFilter, RunId, RunRecord, RunState, StepRecord, StepState};
use crate::store::{StoreError, WorkflowStore};
use crate::workflow::{StepId, Workflow};

/// Keeps runs in two tables of a SQLite file, `workflow_runs` and `workflow_steps`.
///
/// The tables belong to the store: it creates them when they are missing, and a host that
/// passes the path of its own database does not name them in its migrations.
///
/// The store has two connections of its own to the file, one that writes and one that reads:
/// a `save` that waits for another writer does not hold up `load` and `list`. A write waits
/// up to 5 seconds for the file and then fails with "database is locked".
pub struct SqliteStore {
    write: Mutex<Connection>,
    read: Mutex<Connection>,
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
    /// `path` is a file: the two connections of the store must reach the same database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let connect = || -> Result<Connection, StoreError> {
            let conn = Connection::open(&path)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            // With WAL a reader does not wait for a writer.
            conn.pragma_update(None, "journal_mode", "WAL")?;
            Ok(conn)
        };
        let write = connect()?;
        write.execute_batch(TABLES)?;
        Ok(Self {
            write: Mutex::new(write),
            read: Mutex::new(connect()?),
        })
    }
}

fn locked(conn: &Mutex<Connection>) -> MutexGuard<'_, Connection> {
    conn.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WorkflowStore for SqliteStore {
    fn save(&self, run: &RunRecord) -> Result<(), StoreError> {
        let mut conn = locked(&self.write);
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
        let mut conn = locked(&self.read);
        // One transaction: the run and its steps are of the same save.
        let conn = conn.transaction()?;
        let run = conn
            .query_row(
                &format!("SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = ?1"),
                [id.as_str()],
                read_run,
            )
            .optional()?;
        match run {
            Some(run) => Ok(Some(with_steps(&conn, run?)??)),
            None => Ok(None),
        }
    }

    /// A run that cannot be read (a row that a later version wrote) is logged and left out,
    /// so the other runs are still listed and recovered.
    fn list(&self, filter: &RunFilter) -> Result<Vec<RunRecord>, StoreError> {
        let mut conn = locked(&self.read);
        let conn = conn.transaction()?;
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
                |row| Ok((row.get::<_, String>(0)?, read_run(row)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let mut readable = Vec::new();
        for (id, run) in runs {
            let run = match run {
                Ok(run) => with_steps(&conn, run)?,
                unreadable => unreadable,
            };
            match run {
                Ok(run) => readable.push(run),
                Err(error) => tracing::warn!(run = %id, %error, "a workflow run is left out"),
            }
        }
        Ok(readable)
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

/// Adds the steps, in the order of the workflow. The inner error is as in [`read_run`].
fn with_steps(
    conn: &Connection,
    mut run: RunRecord,
) -> rusqlite::Result<Result<RunRecord, StoreError>> {
    let mut query = conn.prepare_cached(
        "SELECT step_id, state, attempt, output, error, started_at, finished_at
         FROM workflow_steps WHERE run_id = ?1",
    )?;
    let mut steps: HashMap<StepId, StepRecord> = HashMap::new();
    let mut rows = query.query([run.id.as_str()])?;
    while let Some(row) = rows.next()? {
        let id = StepId::new(row.get::<_, String>(0)?);
        let state: String = row.get(1)?;
        let Some(state) = StepState::parse(&state) else {
            return Ok(Err(unreadable(format!("state {state}"))));
        };
        let step = StepRecord {
            id: id.clone(),
            state,
            attempt: row.get(2)?,
            output: row.get(3)?,
            error: row.get(4)?,
            started_at: row.get(5)?,
            finished_at: row.get(6)?,
        };
        steps.insert(id, step);
    }
    for def in &run.workflow.steps {
        let Some(step) = steps.remove(&def.id) else {
            return Ok(Err(unreadable(format!("no row for step {}", def.id))));
        };
        run.steps.push(step);
    }
    Ok(Ok(run))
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{Engine, StepContext, StepError, StepOutcome, StepType};

    fn running(id: &str) -> RunRecord {
        let workflow = Workflow::from_yaml("steps: [{ id: a, type: done }]").unwrap();
        RunRecord {
            id: RunId::new(id),
            steps: vec![StepRecord {
                id: StepId::new("a"),
                state: StepState::Running,
                attempt: 1,
                output: None,
                error: None,
                started_at: None,
                finished_at: None,
            }],
            workflow,
            input: serde_json::Value::Null,
            origin: None,
            state: RunState::Running,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            finished_at: None,
            acknowledged: false,
        }
    }

    struct Done;

    #[async_trait]
    impl StepType for Done {
        async fn run(&self, _: StepContext) -> Result<StepOutcome, StepError> {
            Ok(StepOutcome::Done("done".into()))
        }
    }

    #[tokio::test]
    async fn a_run_that_cannot_be_read_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open(dir.path().join("host.sqlite3")).unwrap());
        for id in ["good", "newer", "odd-step", "last"] {
            store.save(&running(id)).unwrap();
        }
        // What a later version that knows `timeout` would have written, read after a rollback.
        let changed = {
            let conn = locked(&store.write);
            conn.execute_batch(
                r#"UPDATE workflow_runs
                   SET definition_json = replace(definition_json, '"retry":0', '"retry":0,"timeout":5')
                   WHERE id = 'newer';
                   UPDATE workflow_steps SET state = 'paused' WHERE run_id = 'odd-step';"#,
            )
            .unwrap();
            conn.total_changes()
        };
        assert_eq!(changed, 8 + 2, "four saves, then both rows changed");

        let ids = |runs: Vec<RunRecord>| -> Vec<String> {
            runs.into_iter().map(|run| run.id.to_string()).collect()
        };
        assert_eq!(
            ids(store.list(&RunFilter::default()).unwrap()),
            ["last", "good"]
        );
        let asked_for = store.load(&RunId::new("newer")).unwrap_err();
        assert!(asked_for.to_string().contains("timeout"), "{asked_for}");

        let (ended, mut end) = mpsc::unbounded_channel();
        let engine = Engine::new(store.clone())
            .step_type("done", Arc::new(Done))
            .on_change(Arc::new(move |run| {
                let _ = ended.send(run.id.to_string());
            }));
        engine.recover().await.unwrap();
        let mut recovered = [end.recv().await.unwrap(), end.recv().await.unwrap()];
        recovered.sort();
        assert_eq!(recovered, ["good", "last"]);
        assert_eq!(
            ids(engine.runs(&RunFilter::default()).unwrap()),
            ["last", "good"]
        );
    }

    #[test]
    fn a_read_does_not_wait_for_a_save_that_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.sqlite3");
        let store = SqliteStore::open(&path).unwrap();
        store.save(&running("first")).unwrap();
        let host = Connection::open(&path).unwrap();
        host.execute_batch("CREATE TABLE host (x); BEGIN IMMEDIATE; INSERT INTO host VALUES (1)")
            .unwrap();

        std::thread::scope(|scope| {
            // Waits for the host's transaction, for up to 5 seconds.
            let save = scope.spawn(|| store.save(&running("second")));
            // With one connection this read waited behind that save, the host's transaction
            // outlived the save's 5 seconds, and the save failed.
            assert_eq!(store.list(&RunFilter::default()).unwrap().len(), 1);
            assert!(store.load(&RunId::new("first")).unwrap().is_some());
            host.execute_batch("COMMIT").unwrap();
            save.join().unwrap().unwrap();
        });
        assert_eq!(store.list(&RunFilter::default()).unwrap().len(), 2);
    }
}
