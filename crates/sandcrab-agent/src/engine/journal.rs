//! The session's journal service: the one writer of its journal, the background flush of
//! what it wrote, and whether saving stopped.
//!
//! It used to be part of the turn state ([`Session`](super::Session)). It is split out so
//! that the session task can record completed steps while a turn runs: the engine hands
//! them over through [`crate::ports::engine`]'s bounded queue and waits for the
//! acknowledgement, and the session services that queue in the same task. Every record,
//! from the turn, the session loop or the queue, goes through this one handle, in the order
//! it is written: one writer, one ordered journal.
//!
//! Every write is synchronous and holds the journal only for itself (a blocking write, as
//! the store is): never across an await, and never while inference or a tool runs. Only
//! [`JournalService::stop_sync`] awaits, and only after the journal is released.

use std::sync::{Arc, Mutex};

use crate::ports::engine::{CompletedStep, StepAck};
use crate::ports::store::JournalWriter;
use crate::store::{BackgroundSync, Record, SessionSummary, StepRecord, StoreError};

use super::Emitter;

/// A shared handle to a session's journal service.
#[derive(Clone)]
pub(crate) struct JournalService {
    state: Arc<Mutex<JournalState>>,
}

struct JournalState {
    /// The session's one writer. `None`: the session is not saved (never was, or saving
    /// stopped after a write failed).
    writer: Option<Box<dyn JournalWriter>>,
    /// Flushes the step records to the disk off the session task.
    sync: Option<BackgroundSync>,
    /// A write failed: no more records are written, and completed steps are told so.
    failed: bool,
}

impl JournalService {
    /// A service over `writer` (`None`: the session is not saved).
    pub(crate) fn new(writer: Option<Box<dyn JournalWriter>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(JournalState {
                writer,
                sync: None,
                failed: false,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JournalState> {
        self.state.lock().expect("journal service")
    }

    /// Is there a journal (has anything been written)?
    pub(crate) fn started(&self) -> bool {
        self.lock().writer.as_ref().is_some_and(|w| w.started())
    }

    /// Is saving off because a write failed?
    fn failed(&self) -> bool {
        self.lock().failed
    }

    /// Append one record and wait for the disk (a turn, reset or end record).
    /// `true`: it is in the journal.
    pub(crate) fn append(&self, out: &Emitter, record: &Record<'_>) -> bool {
        let result = {
            let mut state = self.lock();
            match state.writer.as_mut() {
                Some(writer) => writer.append(record),
                None => return false,
            }
        };
        match result {
            Ok(()) => {
                out.journal_started();
                true
            }
            Err(e) => {
                self.fail(out, &e);
                false
            }
        }
    }

    /// Append one step record without waiting for the disk, and ask for its flush.
    /// `true`: it is in the journal.
    pub(crate) fn write_step(&self, out: &Emitter, record: StepRecord<'_>) -> bool {
        let result = {
            let mut state = self.lock();
            let Some(writer) = state.writer.as_mut() else {
                return false;
            };
            let result = writer.append_unsynced(&Record::Step(record));
            if result.is_ok()
                && let Some(target) = writer.sync_target()
            {
                // The flush runs off this task; the request does not wait.
                state
                    .sync
                    .get_or_insert_with(BackgroundSync::start)
                    .request(target);
            }
            result
        };
        match result {
            Ok(()) => {
                out.journal_started();
                true
            }
            Err(e) => {
                self.fail(out, &e);
                false
            }
        }
    }

    /// Record one completed step, then acknowledge it: the write is before the ack, and
    /// the ack is sent exactly once.
    pub(crate) fn record_completed(&self, out: &Emitter, step: CompletedStep) {
        let (record, reply) = step.into_record();
        let written = self.write_step(out, record);
        let ack = if written || !self.failed() {
            StepAck::Recorded
        } else {
            StepAck::NotSaved
        };
        let _ = reply.send(ack);
    }

    /// Append a durable title change and return the updated summary.
    ///
    /// A failed title write does not stop saving (unlike a failed record): it is reported
    /// to the caller only.
    pub(crate) fn set_title(
        &self,
        out: &Emitter,
        title: Option<&str>,
    ) -> Result<SessionSummary, StoreError> {
        let summary = {
            let mut state = self.lock();
            let Some(writer) = state.writer.as_mut() else {
                return Err(StoreError::NotSaved(out.session.to_string()));
            };
            writer.set_title(title)?
        };
        out.journal_started();
        Ok(summary)
    }

    /// The session is closing: wait for a background flush that is running. After this
    /// nothing but the service holds the journal.
    pub(crate) async fn stop_sync(&self) {
        let sync = self.lock().sync.take();
        if let Some(mut sync) = sync {
            sync.stop().await;
        }
    }

    /// The journal could not be written: say so once and stop saving. The session goes on.
    fn fail(&self, out: &Emitter, e: &StoreError) {
        {
            let mut state = self.lock();
            state.failed = true;
            state.writer = None;
        }
        // Its lock covered the events file too.
        out.stop_saving();
        out.emit(super::EventKind::Error {
            message: format!("this session is no longer saved: {e}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::engine::{EventKind, Events};
    use crate::ports::engine::completed_steps;
    use crate::ports::store::{MemorySessionStore, SessionStore, SyncTarget};
    use crate::store::{SessionHeader, SessionSpec};

    fn record(step: u32, messages: Vec<Value>) -> StepRecord<'static> {
        StepRecord {
            ts: "2026-12-18T00:00:00Z".into(),
            turn: 1,
            step,
            model: "fake-model".into(),
            base: 0,
            messages: std::borrow::Cow::Owned(messages),
            totals: crate::cost::UsageTotals::default(),
            compaction: None,
            provider: None,
        }
    }

    fn io() -> StoreError {
        StoreError::Io {
            path: "test-journal".into(),
            source: std::io::Error::other("disk full"),
        }
    }

    /// A writer whose records or titles fail when told to (it latches nothing itself).
    struct FlakyWriter {
        fail_records: bool,
        fail_titles: bool,
    }

    impl JournalWriter for FlakyWriter {
        fn append(&mut self, _: &Record<'_>) -> Result<(), StoreError> {
            if self.fail_records { Err(io()) } else { Ok(()) }
        }

        fn append_unsynced(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
            self.append(record)
        }

        fn set_title(&mut self, _: Option<&str>) -> Result<SessionSummary, StoreError> {
            if self.fail_titles {
                return Err(io());
            }
            Ok(SessionSummary {
                id: "s1".into(),
                created: "2026-12-18T00:00:00Z".into(),
                last_active: "2026-12-18T00:00:00Z".into(),
                turns: 0,
                model: "fake-model".into(),
                spec: SessionSpec::default(),
                title: None,
            })
        }

        fn started(&self) -> bool {
            true
        }

        fn sync_target(&mut self) -> Option<Arc<dyn SyncTarget>> {
            None
        }
    }

    /// Send one step through the queue and record it, as the session loop does.
    async fn record_step(
        service: &JournalService,
        out: &Emitter,
        queue: &mut crate::ports::engine::CompletedStepQueue,
        steps: &crate::ports::engine::CompletedSteps,
        rec: StepRecord<'static>,
    ) -> Result<StepAck, crate::engine::EngineStopped> {
        let sending = tokio::spawn({
            let steps = steps.clone();
            async move { steps.complete(rec).await }
        });
        let step = queue.next().await.expect("a step");
        service.record_completed(out, step);
        sending.await.unwrap()
    }

    fn errors(events: &mut Events) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let EventKind::Error { message } = ev.kind {
                out.push(message);
            }
        }
        out
    }

    /// A step is in the journal before its ack, and a later failure latches: one error,
    /// no more records, and every step after it is refused.
    #[tokio::test]
    async fn a_failed_step_write_stops_saving_and_acks_not_saved() {
        let out = Arc::new(Emitter::unsaved("s"));
        let mut events = out.events();
        let service = JournalService::new(Some(Box::new(FlakyWriter {
            fail_records: true,
            fail_titles: true,
        })));
        let (steps, mut queue) = completed_steps();

        let message = vec![json!({"role": "user", "content": "a"})];
        assert_eq!(
            record_step(&service, &out, &mut queue, &steps, record(1, message)).await,
            Ok(StepAck::NotSaved)
        );
        // Saving stopped for good, and said so once.
        assert!(!service.started());
        let said = errors(&mut events);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("this session is no longer saved"),
            "{said:?}"
        );

        // The next step is refused too, without another error.
        let message = vec![json!({"role": "user", "content": "b"})];
        assert_eq!(
            record_step(&service, &out, &mut queue, &steps, record(2, message)).await,
            Ok(StepAck::NotSaved)
        );
        assert!(errors(&mut events).is_empty());
    }

    /// A written step is in the journal (and the history's position can move) before the
    /// engine is acknowledged.
    #[tokio::test]
    async fn a_step_is_written_before_it_is_acknowledged() {
        let store = Arc::new(MemorySessionStore::new());
        let header = SessionHeader::new("s1", "fake-model", "sys", SessionSpec::default());
        let (_, writer) = store.create(header).unwrap();
        let out = Arc::new(Emitter::unsaved("s1"));
        let service = JournalService::new(Some(writer));
        let (steps, mut queue) = completed_steps();

        let message = json!({"role": "user", "content": "hi"});
        assert_eq!(
            record_step(
                &service,
                &out,
                &mut queue,
                &steps,
                record(1, vec![message.clone()])
            )
            .await,
            Ok(StepAck::Recorded)
        );
        // The ack came after the write: the store already holds the step.
        assert_eq!(store.load("s1").unwrap().messages, [message]);
        assert!(service.started());
    }

    /// A title reaches the journal through the shared service - and a failed title write
    /// is the caller's error only: it does not stop saving, unlike a failed record.
    #[tokio::test]
    async fn a_title_write_does_not_latch() {
        let store = Arc::new(MemorySessionStore::new());
        let header = SessionHeader::new("s1", "fake-model", "sys", SessionSpec::default());
        let (_, writer) = store.create(header).unwrap();
        let out = Arc::new(Emitter::unsaved("s1"));
        let service = JournalService::new(Some(writer));
        service.append(
            &out,
            &Record::Reset {
                ts: "2026-12-18T00:00:00Z".into(),
            },
        );
        let summary = service.set_title(&out, Some("a title")).unwrap();
        assert_eq!(summary.title.as_deref(), Some("a title"));
        assert!(service.started());
        assert_eq!(store.load("s1").unwrap().title.as_deref(), Some("a title"));

        // A writer that fails only on titles: the error is returned, saving goes on.
        let service = JournalService::new(Some(Box::new(FlakyWriter {
            fail_records: false,
            fail_titles: true,
        })));
        assert!(service.set_title(&out, Some("another")).is_err());
        assert!(service.started());
        assert!(service.append(
            &out,
            &Record::Reset {
                ts: "2026-12-18T00:00:00Z".into(),
            },
        ));
    }
}
