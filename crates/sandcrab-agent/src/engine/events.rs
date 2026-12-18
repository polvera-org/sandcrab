//! The events of a session: their JSON wire shape, and the log every reader reads them from.
//!
//! The engine appends each [`Event`] to one [`EventLog`] per session. Any number of readers
//! ([`Events`]) follow it, each with its own cursor: a reader asks for the events after a
//! `seq` and gets every later one, in order, exactly once, however late it attached and
//! however slowly it reads. Nothing is dropped for a slow reader.
//!
//! A session with a store also writes every event through its
//! [`SessionStore`](crate::ports::store::SessionStore)
//! ([`EventSink`](crate::ports::store::EventSink)), from when its journal starts. The log
//! then keeps only a bounded tail in memory ([`TAIL_EVENTS`], [`TAIL_BYTES`]): a reader
//! behind it reads the older events back from the store, outside the log's lock, taking up
//! each read where the last one stopped. A session without a store keeps every event in
//! memory.
//!
//! Reading back retries an I/O error ([`DISK_ATTEMPTS`]) before it gives up on a range.
//! Events it cannot read (damage in the file, or an error that persists) are passed over
//! with a warning: the reader sees the jump in `seq`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::Notify;
pub use tokio::sync::mpsc::error::TryRecvError;

use super::{Event, EventKind};
use crate::ports::store::{EventPos, SessionStore};
use crate::store::StoreError;

/// Where a reader gets the events that left the in-memory tail: the session's
/// [`SessionStore`] in production, a file in the tests that check how reads behave.
pub(crate) trait EventSource: std::fmt::Debug + Send + Sync {
    /// At most `limit` events with `after < seq < before`, in order, read from `from` on,
    /// and where the next read takes up.
    fn read(
        &self,
        from: EventPos,
        after: u64,
        before: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, EventPos), StoreError>;
}

/// The session store as an [`EventSource`].
#[derive(Clone)]
pub(crate) struct StoreEvents {
    store: Arc<dyn SessionStore>,
    session: String,
}

impl StoreEvents {
    pub(crate) fn new(store: Arc<dyn SessionStore>, session: impl Into<String>) -> Self {
        Self {
            store,
            session: session.into(),
        }
    }
}

impl std::fmt::Debug for StoreEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreEvents")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl EventSource for StoreEvents {
    fn read(
        &self,
        from: EventPos,
        after: u64,
        before: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, EventPos), StoreError> {
        self.store
            .read_events_between(&self.session, from, after, before, limit)
    }
}

/// Events held in memory at most, once they are on disk.
pub const TAIL_EVENTS: usize = 1024;

/// Bytes of events (their JSON lines, and the images they carry) held in memory at most,
/// once they are on disk.
pub const TAIL_BYTES: usize = 4 << 20;

/// Events a reader takes at once.
const BATCH: usize = 256;

/// Reads of the same events from disk that fail with an I/O error before they are passed
/// over. [`Events::recv`] waits [`RETRY_WAIT`], doubled each time, between them.
pub const DISK_ATTEMPTS: u32 = 5;

/// The first wait before reading the disk again after an I/O error.
const RETRY_WAIT: Duration = Duration::from_millis(20);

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
    writer: Option<Box<dyn crate::ports::store::EventSink>>,
    /// The events before the tail are read back from here. `None`: not stored.
    source: Option<Arc<dyn EventSource>>,
    /// The highest `seq` on disk: only those may leave the tail.
    on_disk: u64,
    /// This run delivered [`EventKind::Closed`], or its engine is gone: nothing follows
    /// `last`.
    ended: bool,
}

/// What a reader finds after its cursor.
enum Fetch {
    Ready(VecDeque<Event>),
    /// The next events are only in storage: read them from this source, before this `seq`.
    Disk(Arc<dyn EventSource>, u64),
    Wait,
    End,
}

impl EventLog {
    /// A log that continues after `last` (a resumed session's events on disk), writing to
    /// `writer` when it is set and reading older events back from `source`.
    pub(crate) fn new(
        last: u64,
        writer: Option<Box<dyn crate::ports::store::EventSink>>,
        source: Option<Arc<dyn EventSource>>,
    ) -> Self {
        let on_disk = writer.as_ref().map_or(0, |w| w.written());
        Self {
            state: Mutex::new(LogState {
                last,
                tail: VecDeque::new(),
                tail_bytes: 0,
                writer,
                source,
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
                st.unsaved(&e, session, at);
            }
            st.evict();
        }
        self.changed.notify_waiters();
    }

    /// The session's journal started: write the events held until now, and the next ones
    /// as they come. A failure is said like that of a write, as an event of `session` at
    /// `at`.
    pub(crate) fn begin_saving(&self, session: &Arc<str>, at: Duration) {
        {
            let mut guard = self.lock();
            let st = &mut *guard;
            let Some(w) = &mut st.writer else {
                return;
            };
            let res = w.begin();
            st.on_disk = w.written();
            if let Err(e) = res {
                st.unsaved(&e, session.clone(), at);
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
            && let Some(source) = &st.source
        {
            return Fetch::Disk(source.clone(), first);
        }
        // Without a source nothing ever left the tail: a cursor before it is before `seq` 1.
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
    /// Writing failed: the events stay in memory from here on. Said once, in the stream
    /// itself unless it just ended.
    fn unsaved(&mut self, e: &StoreError, session: Arc<str>, at: Duration) {
        tracing::warn!("{e}");
        self.writer = None;
        if !self.ended {
            self.last += 1;
            let seq = self.last;
            self.append(Event {
                session,
                seq,
                at,
                kind: EventKind::Error {
                    message: format!("the session's events are no longer saved: {e}"),
                },
            });
        }
    }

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
    /// Where the next read of the events takes up: past the lines this reader took from
    /// the store, so catching up reads each line once.
    pos: EventPos,
    /// Reads from disk that failed with an I/O error in a row.
    failures: u32,
}

/// What became of a read from disk.
enum Disk {
    /// Taken, or passed over: go on.
    Done,
    /// An I/O error: read again after a wait.
    Retry,
}

impl Events {
    pub(crate) fn new(log: Arc<EventLog>, after_seq: u64) -> Self {
        Self {
            log,
            next: after_seq.saturating_add(1),
            buf: VecDeque::new(),
            pos: EventPos::default(),
            failures: 0,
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
                Fetch::Disk(source, before) => {
                    let (from, after) = (self.pos, self.next - 1);
                    let read = tokio::task::spawn_blocking(move || {
                        source.read(from, after, before, BATCH)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(StoreError::Io {
                            path: PathBuf::new(),
                            source: std::io::Error::other(e),
                        })
                    });
                    if let Disk::Retry = self.take_disk(read, before) {
                        tokio::time::sleep(RETRY_WAIT * (1 << (self.failures - 1))).await;
                    }
                }
                Fetch::Wait => changed.await,
                Fetch::End => return None,
            }
        }
    }

    /// The next event if there is one now. Reads from disk without waiting for a thread.
    /// A read from disk that failed with an I/O error is [`TryRecvError::Empty`]: the next
    /// call reads again (up to [`DISK_ATTEMPTS`] times before those events are passed over).
    pub fn try_recv(&mut self) -> Result<Event, TryRecvError> {
        loop {
            if let Some(ev) = self.buf.pop_front() {
                return Ok(ev);
            }
            match self.log.fetch(self.next) {
                Fetch::Ready(batch) => self.take(batch),
                Fetch::Disk(source, before) => {
                    let read = source.read(self.pos, self.next - 1, before, BATCH);
                    if let Disk::Retry = self.take_disk(read, before) {
                        return Err(TryRecvError::Empty);
                    }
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

    /// Events read back from the store, before `before`. An I/O error is read again, up to
    /// [`DISK_ATTEMPTS`] times. Events storage lacks, or holds damaged, and those an I/O
    /// error keeps from being read, are passed over: the reader goes on with what memory
    /// holds, rather than stop or spin.
    fn take_disk(&mut self, read: Result<(Vec<Event>, EventPos), StoreError>, before: u64) -> Disk {
        match read {
            Ok((evs, pos)) => {
                self.failures = 0;
                self.pos = pos;
                if evs.is_empty() {
                    tracing::warn!(
                        "session events {}..{before} are missing from disk; skipped",
                        self.next
                    );
                    self.next = before;
                } else {
                    self.take(evs.into());
                }
            }
            Err(e @ StoreError::Io { .. }) if self.failures + 1 < DISK_ATTEMPTS => {
                self.failures += 1;
                tracing::debug!(
                    "session events from {} (attempt {}): {e}; reading again",
                    self.next,
                    self.failures
                );
                return Disk::Retry;
            }
            Err(e) => {
                self.failures = 0;
                tracing::warn!("session events {}..{before}: {e}; skipped", self.next);
                self.next = before;
            }
        }
        Disk::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{EVENT_LINES_READ, EventWriter};

    /// The events file as an [`EventSource`] (the store is tested in `ports::store`).
    #[derive(Debug)]
    struct FileEvents(PathBuf);

    impl EventSource for FileEvents {
        fn read(
            &self,
            from: EventPos,
            after: u64,
            before: u64,
            limit: usize,
        ) -> Result<(Vec<Event>, EventPos), StoreError> {
            crate::store::read_events_between(&self.0, from.0, after, before, limit)
                .map(|(events, pos)| (events, EventPos(pos)))
        }
    }

    /// The file adapter's sink, without a store around it.
    #[derive(Debug)]
    struct FileSink(EventWriter);

    impl crate::ports::store::EventSink for FileSink {
        fn begin(&mut self) -> Result<(), StoreError> {
            self.0.begin()
        }

        fn write(&mut self, event: &Event) -> Result<usize, StoreError> {
            self.0.write(event)
        }

        fn written(&self) -> u64 {
            self.0.written()
        }
    }

    /// A saved log of `n` text deltas (its journal started), of which memory holds a tail.
    fn saved_log(dir: &std::path::Path, n: u64) -> (Arc<EventLog>, PathBuf) {
        let path = dir.join("s.events");
        let log = Arc::new(EventLog::new(
            0,
            Some(Box::new(FileSink(EventWriter::create(&path)))),
            Some(Arc::new(FileEvents(path.clone()))),
        ));
        let session: Arc<str> = Arc::from("s");
        log.begin_saving(&session, Duration::ZERO);
        for i in 0..n {
            log.push(|seq| Event {
                session: session.clone(),
                seq,
                at: Duration::ZERO,
                kind: EventKind::TextDelta {
                    text: format!("delta {i}"),
                },
            });
        }
        log.end();
        (log, path)
    }

    fn lines_read() -> u64 {
        EVENT_LINES_READ.with(std::cell::Cell::get)
    }

    /// Catching up on `n` events from disk reads each line of the file once, not the file
    /// from its start for every batch.
    #[test]
    fn catching_up_from_disk_reads_each_line_once() {
        let dir = tempfile::tempdir().unwrap();
        let n = 20 * BATCH as u64;
        let (log, path) = saved_log(dir.path(), n);
        assert_eq!(crate::store::read_events(&path, 0).unwrap().len() as u64, n);

        let before = lines_read();
        let mut r = Events::new(log, 0);
        let mut seqs = Vec::new();
        while let Ok(ev) = r.try_recv() {
            seqs.push(ev.seq);
        }
        assert_eq!(seqs, (1..=n).collect::<Vec<_>>(), "every event, in order");
        let read = lines_read() - before;
        let on_disk_only = n - TAIL_EVENTS as u64;
        // Each line before the tail once, and at most the first line of the tail once per
        // batch (where a read stops). Rescanning from the start would be ~n²/(2·BATCH).
        assert!(
            read <= on_disk_only + on_disk_only.div_ceil(BATCH as u64),
            "{read} lines read to catch up on {on_disk_only} events"
        );
    }

    /// An I/O error is read again rather than skipped: the events are delivered once the
    /// file can be read. One that persists is passed over after [`DISK_ATTEMPTS`] reads.
    #[test]
    fn io_errors_are_retried_before_events_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let n = 2 * TAIL_EVENTS as u64;
        let (log, path) = saved_log(dir.path(), n);
        let away = dir.path().join("away");

        // Gone for a moment (as with no file handle left): nothing yet, then everything.
        std::fs::rename(&path, &away).unwrap();
        let mut r = Events::new(log.clone(), 0);
        for _ in 0..DISK_ATTEMPTS - 1 {
            assert!(matches!(r.try_recv(), Err(TryRecvError::Empty)));
        }
        std::fs::rename(&away, &path).unwrap();
        let mut seqs = Vec::new();
        while let Ok(ev) = r.try_recv() {
            seqs.push(ev.seq);
        }
        assert_eq!(seqs, (1..=n).collect::<Vec<_>>(), "nothing skipped");

        // Gone for good: the events only on disk are passed over, the tail is delivered.
        std::fs::rename(&path, &away).unwrap();
        let mut r = Events::new(log, 0);
        for _ in 0..DISK_ATTEMPTS - 1 {
            assert!(matches!(r.try_recv(), Err(TryRecvError::Empty)));
        }
        let first = r.try_recv().unwrap();
        assert_eq!(first.seq, n - TAIL_EVENTS as u64 + 1, "skipped to the tail");
    }

    /// `recv` waits between attempts instead of skipping at once.
    #[tokio::test]
    async fn recv_retries_an_io_error_after_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let n = 2 * TAIL_EVENTS as u64;
        let (log, path) = saved_log(dir.path(), n);
        let away = dir.path().join("away");
        std::fs::rename(&path, &away).unwrap();
        let mut r = Events::new(log, 0);
        let back = tokio::spawn(async move {
            tokio::time::sleep(RETRY_WAIT).await;
            std::fs::rename(&away, &path).unwrap();
        });
        assert_eq!(r.recv().await.unwrap().seq, 1, "nothing skipped");
        back.await.unwrap();
    }
}
