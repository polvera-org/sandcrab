//! The events of a session: their JSON wire shape, and the log every reader reads them from.
//!
//! The engine appends each [`Event`] to one [`EventLog`] per session. Any number of readers
//! ([`Events`]) follow it, each with its own cursor: a reader asks for the events after a
//! `seq` and gets every later one, in order, exactly once, however late it attached and
//! however slowly it reads. Nothing is dropped for a slow reader.
//!
//! A session with a store also writes every event to `<id>.events` next to its journal
//! ([`crate::store::EventWriter`]). The log then keeps only a bounded tail in memory
//! ([`TAIL_EVENTS`], [`TAIL_BYTES`]): a reader behind it reads the older events back from
//! that file, outside the log's lock. A session without a store keeps every event in
//! memory.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;
pub use tokio::sync::mpsc::error::TryRecvError;

use super::{Event, EventKind};
use crate::store::{EventWriter, StoreError};

/// Events held in memory at most, once they are on disk.
pub const TAIL_EVENTS: usize = 1024;

/// Bytes of events (their JSON lines, and the images they carry) held in memory at most,
/// once they are on disk.
pub const TAIL_BYTES: usize = 4 << 20;

/// Events a reader takes at once.
const BATCH: usize = 256;

/// `Duration` as whole microseconds (`u64`), the unit of [`super::timing`].
pub(crate) mod micros {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(super::super::timing::us(*d))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        u64::deserialize(d).map(Duration::from_micros)
    }
}

/// `Option<Duration>` as whole microseconds, or `null`.
pub(crate) mod opt_micros {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    #[allow(clippy::ref_option)] // The signature `serde(with)` calls.
    pub(crate) fn serialize<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
        match d {
            Some(d) => s.serialize_some(&super::super::timing::us(*d)),
            None => s.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Duration>, D::Error> {
        Ok(Option::<u64>::deserialize(d)?.map(Duration::from_micros))
    }
}

/// `Arc<T>` as `T`, without serde's `rc` feature.
pub(crate) mod arc {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(crate) fn serialize<T: Serialize + ?Sized, S: Serializer>(
        v: &Arc<T>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        T::serialize(v, s)
    }

    pub(crate) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Arc<T>, D::Error> {
        T::deserialize(d).map(Arc::new)
    }
}

/// `Arc<str>` as a string.
pub(crate) mod arc_str {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(v: &Arc<str>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(v)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
        String::deserialize(d).map(Arc::from)
    }
}

/// [`super::ContextUsage`] as `{"used": .., "window": ..}`.
pub(crate) mod context_usage {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::super::ContextUsage;

    #[derive(Serialize, Deserialize)]
    struct Wire {
        used: u64,
        window: u64,
    }

    pub(crate) fn serialize<S: Serializer>(c: &ContextUsage, s: S) -> Result<S::Ok, S::Error> {
        Wire {
            used: c.used,
            window: c.window,
        }
        .serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ContextUsage, D::Error> {
        let w = Wire::deserialize(d)?;
        Ok(ContextUsage {
            used: w.used,
            window: w.window,
        })
    }
}

/// The events of one session, for every reader. See the module docs.
#[derive(Debug)]
pub(crate) struct EventLog {
    state: Mutex<LogState>,
    /// Woken on every append and at the end.
    changed: Notify,
}

#[derive(Debug)]
struct LogState {
    /// `seq` of the last event appended (of an earlier run when none was this run).
    last: u64,
    /// The newest events, in order, each with what it costs to hold.
    tail: VecDeque<(Event, usize)>,
    tail_bytes: usize,
    /// Writes the events to disk. `None`: the session is not saved, or stopped being saved.
    writer: Option<EventWriter>,
    /// The file the events before the tail are read back from.
    file: Option<PathBuf>,
    /// The highest `seq` in that file: only those may leave the tail.
    on_disk: u64,
    /// This run delivered [`EventKind::Closed`], or its engine is gone: nothing follows
    /// `last`.
    ended: bool,
}

/// What a reader finds after its cursor.
enum Fetch {
    Ready(VecDeque<Event>),
    /// The next events are only on disk: read them from this file, before this `seq`.
    Disk(PathBuf, u64),
    Wait,
    End,
}

impl EventLog {
    /// A log that continues after `last` (a resumed session's events on disk), writing to
    /// `writer` when it is set.
    pub(crate) fn new(last: u64, writer: Option<EventWriter>) -> Self {
        let file = writer.as_ref().map(|w| w.path().to_owned());
        let on_disk = writer.as_ref().map_or(0, EventWriter::written);
        Self {
            state: Mutex::new(LogState {
                last,
                tail: VecDeque::new(),
                tail_bytes: 0,
                writer,
                file,
                on_disk,
                ended: false,
            }),
            changed: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().expect("event log lock")
    }

    /// Append the next event: `make` is given its `seq`. Numbered, stored and written under
    /// one lock, so `seq` order is file order and reader order.
    pub(crate) fn push(&self, make: impl FnOnce(u64) -> Event) {
        {
            let mut st = self.lock();
            if st.ended {
                return;
            }
            st.last += 1;
            let ev = make(st.last);
            let (session, at) = (ev.session.clone(), ev.at);
            if let Some(e) = st.append(ev) {
                // The events stay in memory from here on. Said once, in the stream itself
                // unless it just ended.
                tracing::warn!("{e}");
                st.writer = None;
                if !st.ended {
                    st.last += 1;
                    let seq = st.last;
                    st.append(Event {
                        session,
                        seq,
                        at,
                        kind: EventKind::Error {
                            message: format!("the session's events are no longer saved: {e}"),
                        },
                    });
                }
            }
            st.evict();
        }
        self.changed.notify_waiters();
    }

    /// Stop writing events (the session's journal is no longer written, so its lock is
    /// gone). What is on disk stays readable.
    pub(crate) fn stop_saving(&self) {
        self.lock().writer = None;
    }

    /// Nothing more comes: the engine is gone.
    pub(crate) fn end(&self) {
        self.lock().ended = true;
        self.changed.notify_waiters();
    }

    fn fetch(&self, next: u64) -> Fetch {
        let st = self.lock();
        let first = st.tail.front().map_or(st.last + 1, |(e, _)| e.seq);
        if next < first
            && let Some(file) = &st.file
        {
            return Fetch::Disk(file.clone(), first);
        }
        // Without a file nothing ever left the tail: a cursor before it is before `seq` 1.
        let skip = usize::try_from(next.saturating_sub(first)).unwrap_or(usize::MAX);
        if skip < st.tail.len() {
            return Fetch::Ready(
                st.tail
                    .iter()
                    .skip(skip)
                    .take(BATCH)
                    .map(|(e, _)| e.clone())
                    .collect(),
            );
        }
        if st.ended { Fetch::End } else { Fetch::Wait }
    }
}

impl LogState {
    /// Store one event; a write that failed is returned (the event is stored anyway).
    fn append(&mut self, ev: Event) -> Option<StoreError> {
        let mut size = std::mem::size_of::<Event>();
        if let EventKind::ToolCallFinished { outcome, .. } = &ev.kind {
            size += outcome.image.as_ref().map_or(0, |i| i.data.len());
        }
        if matches!(ev.kind, EventKind::Closed { .. }) {
            self.ended = true;
        }
        let mut failed = None;
        if let Some(w) = &mut self.writer {
            match w.write(&ev) {
                Ok(line) => size += line,
                Err(e) => failed = Some(e),
            }
            self.on_disk = w.written();
            if self.on_disk > 0 && self.file.is_none() {
                self.file = Some(w.path().to_owned());
            }
        }
        self.tail.push_back((ev, size));
        self.tail_bytes += size;
        failed
    }

    /// Drop the oldest events that are on disk while the tail is over its bounds.
    fn evict(&mut self) {
        while self.tail.len() > TAIL_EVENTS || self.tail_bytes > TAIL_BYTES {
            match self.tail.front() {
                Some((e, size)) if e.seq <= self.on_disk => {
                    self.tail_bytes -= size;
                    self.tail.pop_front();
                }
                _ => break,
            }
        }
    }
}

/// One reader of a session's events, in `seq` order, from where it attached. Ends (`None`)
/// once [`EventKind::Closed`] of the running engine was delivered, or the engine is gone
/// and every event was delivered.
#[derive(Debug)]
pub struct Events {
    log: Arc<EventLog>,
    /// The next `seq` to deliver.
    next: u64,
    /// Fetched, not delivered yet.
    buf: VecDeque<Event>,
}

impl Events {
    pub(crate) fn new(log: Arc<EventLog>, after_seq: u64) -> Self {
        Self {
            log,
            next: after_seq.saturating_add(1),
            buf: VecDeque::new(),
        }
    }

    /// The next event; waits for it. `None` at the end. Cancel safe: an event is taken only
    /// when this returns it.
    pub async fn recv(&mut self) -> Option<Event> {
        loop {
            if let Some(ev) = self.buf.pop_front() {
                return Some(ev);
            }
            let log = self.log.clone();
            let changed = log.changed.notified();
            tokio::pin!(changed);
            // Registered before the check: an append in between is not missed.
            changed.as_mut().enable();
            match log.fetch(self.next) {
                Fetch::Ready(batch) => self.take(batch),
                Fetch::Disk(path, before) => {
                    let after = self.next - 1;
                    let read = tokio::task::spawn_blocking(move || {
                        crate::store::read_events_between(&path, after, before, BATCH)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(StoreError::Io {
                            path: PathBuf::new(),
                            source: std::io::Error::other(e),
                        })
                    });
                    self.take_disk(read, before);
                }
                Fetch::Wait => changed.await,
                Fetch::End => return None,
            }
        }
    }

    /// The next event if there is one now. Reads from disk without waiting for a thread.
    pub fn try_recv(&mut self) -> Result<Event, TryRecvError> {
        loop {
            if let Some(ev) = self.buf.pop_front() {
                return Ok(ev);
            }
            match self.log.fetch(self.next) {
                Fetch::Ready(batch) => self.take(batch),
                Fetch::Disk(path, before) => {
                    let read =
                        crate::store::read_events_between(&path, self.next - 1, before, BATCH);
                    self.take_disk(read, before);
                }
                Fetch::Wait => return Err(TryRecvError::Empty),
                Fetch::End => return Err(TryRecvError::Disconnected),
            }
        }
    }

    fn take(&mut self, batch: VecDeque<Event>) {
        for ev in batch {
            if ev.seq >= self.next {
                self.next = ev.seq + 1;
                self.buf.push_back(ev);
            }
        }
    }

    /// Events read back from disk. A file that cannot be read (or lacks them) is passed
    /// over: the reader goes on with what memory holds, rather than stop or spin.
    fn take_disk(&mut self, read: Result<Vec<Event>, StoreError>, before: u64) {
        match read {
            Ok(evs) if !evs.is_empty() => self.take(evs.into()),
            Ok(_) => {
                tracing::warn!(
                    "session events {}..{before} are missing from disk; skipped",
                    self.next
                );
                self.next = before;
            }
            Err(e) => {
                tracing::warn!("session events from {}: {e}; skipped", self.next);
                self.next = before;
            }
        }
    }
}
