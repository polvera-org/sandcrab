//! The session store port: one [`SessionStore`] per storage root, one [`JournalWriter`]
//! per live session, and the [`EventSink`] a session's events are written through.
//!
//! This is the storage boundary of `docs/agent-ports.md` (port 1): persistence, recovery
//! and replay. The session task writes behind it; front ends read through it. Two adapters
//! ship: [`FileSessionStore`], which wraps the existing filesystem journal of
//! [`crate::store`], and [`MemorySessionStore`], an in-memory store with the same recovery
//! semantics for tests (and for proving that the boundary is real).
//!
//! Every method is synchronous and blocking (plain `std::io`, like the store it wraps):
//! call it from a blocking thread, and never await inference or a tool while holding a
//! journal.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::engine::Event;
use crate::store;
use crate::store::{
    EventWriter, EventsPos, LoadedSession, Record, SeqOnly, SessionHeader, SessionSummary,
    SessionWriter, StoreError,
};

/// Where a reader of an event stream stands.
///
/// Opaque to the caller: [`SessionStore::read_events_between`] returns it with the events
/// it read, and the next call passes it back, so following a stream batch by batch reads
/// each line once. [`Default`] is the start of the stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventPos(pub(crate) EventsPos);

/// A handle whose written bytes can be flushed to durable storage, off the task that
/// wrote them ([`crate::store::BackgroundSync`]).
///
/// The file adapter hands out the journal's open file; a store without durable writes
/// ([`MemorySessionStore`]) hands out nothing.
pub trait SyncTarget: Send + Sync {
    /// Flush what was written so far (for a file: `fdatasync`).
    fn sync_data(&self) -> io::Result<()>;
}

impl SyncTarget for File {
    fn sync_data(&self) -> io::Result<()> {
        File::sync_data(self)
    }
}

/// The one writer of a live session's journal.
///
/// Blocking: every call reaches storage (or the in-memory state of a test store) on the
/// calling thread. The file adapter is [`crate::store::SessionWriter`] behind this trait;
/// paths and descriptors stay inside it.
pub trait JournalWriter: Send {
    /// Append one record: durable when this returns.
    fn append(&mut self, record: &Record<'_>) -> Result<(), StoreError>;

    /// Append one record without waiting for the disk: it is written (a reader sees it,
    /// and it outlives this process), but not yet durable against a power cut. Flush it
    /// off the hot path with [`crate::store::BackgroundSync`].
    fn append_unsynced(&mut self, record: &Record<'_>) -> Result<(), StoreError>;

    /// Append a durable title change and return the updated summary.
    fn set_title(&mut self, title: Option<&str>) -> Result<SessionSummary, StoreError>;

    /// Has anything been written (does the journal exist)?
    fn started(&self) -> bool;

    /// A handle to flush what [`Self::append_unsynced`] wrote. `None` when nothing was
    /// written yet, or when the storage needs no flush (memory).
    fn sync_target(&mut self) -> Option<Arc<dyn SyncTarget>>;
}

/// The one writer of a live session's stored events.
///
/// Blocking, like [`JournalWriter`]. The file adapter is
/// [`crate::store::EventWriter`] behind this trait. Call it while holding the session's
/// journal (its lock covers the events).
pub trait EventSink: std::fmt::Debug + Send {
    /// The session's journal exists now: write the events held until now, and every
    /// later one as it comes. Does nothing the second time.
    fn begin(&mut self) -> Result<(), StoreError>;

    /// Append one event; returns the length of its stored line.
    fn write(&mut self, event: &Event) -> Result<usize, StoreError>;

    /// `seq` of the last event stored (0: none yet).
    fn written(&self) -> u64;
}

/// One storage root: journals, their summaries and event streams by session id.
///
/// Shared (`Send + Sync`): any number of readers at once, one [`JournalWriter`] per live
/// session. Blocking, like the file adapter it wraps: see the module docs.
pub trait SessionStore: Send + Sync {
    /// Start a new session's writer: nothing is stored until its first record. The id is
    /// the header's, or one the store assigns.
    ///
    /// Fails with [`StoreError::Locked`] when a session of that id already exists: a
    /// stored session is resumed, never started again.
    fn create(&self, header: SessionHeader)
    -> Result<(String, Box<dyn JournalWriter>), StoreError>;

    /// Lock the session's journal, then read it: what is returned is what storage holds
    /// while no other writer can change it. Only an incomplete last line (a write cut by
    /// a crash) is cut; a complete last line that does not parse is refused
    /// ([`StoreError::Corrupt`]), so that nothing is cut off.
    fn resume_locked(
        &self,
        id: &str,
    ) -> Result<(LoadedSession, Box<dyn JournalWriter>), StoreError>;

    /// Continue a journal an earlier [`Self::load`] read (`valid_len` is what it saw).
    ///
    /// Fails with [`StoreError::Changed`] when storage holds other complete records by
    /// now: load again. Prefer [`Self::resume_locked`], which reads under the lock in the
    /// first place.
    fn resume(&self, id: &str, valid_len: u64) -> Result<Box<dyn JournalWriter>, StoreError>;

    /// Continue the journal an earlier [`Self::load`] read, by the loaded session's own
    /// path: a journal recovered under another file name still resumes the file it came
    /// from, not a session of the same id elsewhere.
    ///
    /// The default goes through [`Self::resume`] by id; a store whose sessions are files
    /// overrides it to target [`LoadedSession::path`].
    fn resume_loaded(&self, loaded: &LoadedSession) -> Result<Box<dyn JournalWriter>, StoreError> {
        self.resume(&loaded.header.id, loaded.valid_len)
    }

    /// Read and replay a stored session.
    fn load(&self, id: &str) -> Result<LoadedSession, StoreError>;

    /// A stored session for listings: from its summary when that is current, else from
    /// its journal.
    fn summarize(&self, id: &str) -> Result<SessionSummary, StoreError>;

    /// Every stored session, most recently active first.
    fn list(&self) -> Result<Vec<SessionSummary>, StoreError>;

    /// Set or clear the title of a stored, inactive session.
    fn set_title(&self, id: &str, title: Option<&str>) -> Result<SessionSummary, StoreError>;

    /// Delete an inactive session and everything stored with it.
    fn delete(&self, id: &str) -> Result<(), StoreError>;

    /// The sink of the session's stored events, and the `seq` to go on from:
    /// `(last seq stored, the sink)`.
    ///
    /// `journal_started`: the session's journal exists (and the caller holds its lock),
    /// so its events are continued; else a new events stream is started, holding events
    /// until [`EventSink::begin`]. A store that keeps no events returns `Ok(None)`.
    ///
    /// The inner error still comes with the last `seq` that could be read, so a stream
    /// that cannot be continued is reported without losing where the numbering stands.
    fn events(
        &self,
        id: &str,
        journal_started: bool,
    ) -> (u64, Result<Option<Box<dyn EventSink>>, StoreError>);

    /// The stored events of a session with a `seq` above `after`, in order.
    fn read_events(&self, id: &str, after: u64) -> Result<Vec<Event>, StoreError>;

    /// At most `limit` stored events with `after < seq < before`, in order, read from
    /// `from` on, and where the next read takes up.
    fn read_events_between(
        &self,
        id: &str,
        from: EventPos,
        after: u64,
        before: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, EventPos), StoreError>;
}

/// The filesystem [`SessionStore`]: the journal, summary and events files of
/// [`crate::store`] under one directory.
#[derive(Debug, Clone)]
pub struct FileSessionStore {
    root: PathBuf,
}

impl FileSessionStore {
    /// A store of the sessions under `root` (`<state root>/agent/sessions`).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

/// The journal of `id`, checked: a valid id of a session that exists.
fn existing_journal(root: &Path, id: &str) -> Result<PathBuf, StoreError> {
    if !store::valid_session_id(id) {
        return Err(StoreError::BadId(id.to_owned()));
    }
    let path = store::journal_path(root, id);
    if !path.is_file() {
        return Err(StoreError::NotFound(id.to_owned()));
    }
    Ok(path)
}

impl SessionStore for FileSessionStore {
    fn create(
        &self,
        header: SessionHeader,
    ) -> Result<(String, Box<dyn JournalWriter>), StoreError> {
        let id = header.id.clone();
        if !store::valid_session_id(&id) {
            return Err(StoreError::BadId(id));
        }
        let path = store::journal_path(&self.root, &id);
        if path.exists() {
            return Err(StoreError::Locked { path });
        }
        let writer = SessionWriter::create(&path, header);
        Ok((id, Box::new(FileJournalWriter(writer))))
    }

    fn resume_locked(
        &self,
        id: &str,
    ) -> Result<(LoadedSession, Box<dyn JournalWriter>), StoreError> {
        let path = existing_journal(&self.root, id)?;
        let (loaded, writer) = SessionWriter::resume_locked(&path)?;
        Ok((loaded, Box::new(FileJournalWriter(writer))))
    }

    fn resume(&self, id: &str, valid_len: u64) -> Result<Box<dyn JournalWriter>, StoreError> {
        let path = existing_journal(&self.root, id)?;
        let writer = SessionWriter::resume(&path, valid_len)?;
        Ok(Box::new(FileJournalWriter(writer)))
    }

    fn resume_loaded(&self, loaded: &LoadedSession) -> Result<Box<dyn JournalWriter>, StoreError> {
        let writer = SessionWriter::resume(&loaded.path, loaded.valid_len)?;
        Ok(Box::new(FileJournalWriter(writer)))
    }

    fn load(&self, id: &str) -> Result<LoadedSession, StoreError> {
        store::load_id(&self.root, id)
    }

    fn summarize(&self, id: &str) -> Result<SessionSummary, StoreError> {
        store::summarize_id(&self.root, id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        store::list(&self.root)
    }

    fn set_title(&self, id: &str, title: Option<&str>) -> Result<SessionSummary, StoreError> {
        store::set_title(&self.root, id, title)
    }

    fn delete(&self, id: &str) -> Result<(), StoreError> {
        store::delete(&self.root, id)
    }

    fn events(
        &self,
        id: &str,
        journal_started: bool,
    ) -> (u64, Result<Option<Box<dyn EventSink>>, StoreError>) {
        if !store::valid_session_id(id) {
            return (0, Err(StoreError::BadId(id.to_owned())));
        }
        let path = store::events_path(&self.root, id);
        if journal_started {
            if !store::journal_path(&self.root, id).is_file() {
                return (0, Err(StoreError::NotFound(id.to_owned())));
            }
            match EventWriter::resume(&path) {
                (last, Ok(writer)) => (last, Ok(Some(Box::new(FileEventSink(writer))))),
                (last, Err(e)) => (last, Err(e)),
            }
        } else {
            (
                0,
                Ok(Some(Box::new(FileEventSink(EventWriter::create(&path))))),
            )
        }
    }

    fn read_events(&self, id: &str, after: u64) -> Result<Vec<Event>, StoreError> {
        store::read_events_id(&self.root, id, after)
    }

    fn read_events_between(
        &self,
        id: &str,
        from: EventPos,
        after: u64,
        before: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, EventPos), StoreError> {
        existing_journal(&self.root, id)?;
        let path = store::events_path(&self.root, id);
        if !path.is_file() {
            return Ok((Vec::new(), from));
        }
        let (events, pos) = store::read_events_between(&path, from.0, after, before, limit)?;
        Ok((events, EventPos(pos)))
    }
}

/// The file adapter's [`JournalWriter`]: the existing [`SessionWriter`].
#[derive(Debug)]
pub struct FileJournalWriter(SessionWriter);

impl JournalWriter for FileJournalWriter {
    fn append(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.0.append(record)
    }

    fn append_unsynced(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.0.append_unsynced(record)
    }

    fn set_title(&mut self, title: Option<&str>) -> Result<SessionSummary, StoreError> {
        self.0.set_title(title)
    }

    fn started(&self) -> bool {
        self.0.started()
    }

    fn sync_target(&mut self) -> Option<Arc<dyn SyncTarget>> {
        let file: Arc<File> = self.0.sync_file()?;
        Some(file)
    }
}

/// The file adapter's [`EventSink`]: the existing [`EventWriter`].
#[derive(Debug)]
pub struct FileEventSink(EventWriter);

impl EventSink for FileEventSink {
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

/// A session id as a path-shaped handle, for the [`StoreError`] and [`LoadedSession`]
/// fields the file adapter fills with real paths.
fn memory_path(id: &str) -> PathBuf {
    PathBuf::from(format!("memory://{id}"))
}

/// One session in a [`MemorySessionStore`], as the filesystem would hold it: the journal
/// as complete lines plus a tail a failed write cut, and the events beside it.
#[derive(Debug, Default)]
struct MemSession {
    /// Complete journal lines, without their newline, the header's first.
    lines: Vec<Vec<u8>>,
    /// Bytes after the last newline: a line a write cut (a crash).
    partial: Vec<u8>,
    events: MemEvents,
    /// A writer holds the session.
    locked: bool,
    /// The next append writes half its line and fails (a failed write, for tests).
    fail_next_append: bool,
}

impl MemSession {
    /// Has the journal started (would the file exist)?
    fn started(&self) -> bool {
        !self.lines.is_empty() || !self.partial.is_empty()
    }

    /// The journal's length in bytes.
    fn journal_len(&self) -> u64 {
        self.lines.iter().map(|l| l.len() as u64 + 1).sum::<u64>() + self.partial.len() as u64
    }

    fn journal_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.journal_len() as usize);
        for line in &self.lines {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(&self.partial);
        bytes
    }
}

/// The stored events of one session.
#[derive(Debug, Default)]
struct MemEvents {
    /// Complete event lines, without their newline.
    lines: Vec<Vec<u8>>,
    /// Bytes after the last newline: a write cut (a crash).
    partial: Vec<u8>,
}

/// Read and replay a memory session's journal.
fn load_session(session: &MemSession, id: &str) -> Result<LoadedSession, StoreError> {
    if !session.started() {
        return Err(StoreError::NotFound(id.to_owned()));
    }
    store::replay_journal(&memory_path(id), &session.journal_bytes())
}

/// Summarise a memory session's journal.
fn summarize_session(session: &MemSession, id: &str) -> Result<SessionSummary, StoreError> {
    if !session.started() {
        return Err(StoreError::NotFound(id.to_owned()));
    }
    store::summarize_journal(&memory_path(id), &session.journal_bytes())
}

/// The loaded state of a session about to be written: a torn tail is cut, a complete
/// last record that does not parse is refused, as [`SessionWriter::resume_locked`] does.
fn open_for_write(session: &mut MemSession, id: &str) -> Result<LoadedSession, StoreError> {
    let loaded = load_session(session, id)?;
    if session.journal_len() > loaded.valid_len {
        if loaded.unparsed_tail {
            return Err(StoreError::Corrupt {
                path: memory_path(id),
                line: loaded.records + 1,
                message: "the last record is complete but not understood (written by a \
                          newer crab, or damaged); the session is not continued, so \
                          that nothing is cut off"
                    .into(),
            });
        }
        session.partial.clear();
    }
    Ok(loaded)
}

/// One record as its journal line, without the newline.
fn record_line(record: &Record<'_>, id: &str) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(record).map_err(|e| StoreError::Io {
        path: memory_path(id),
        source: io::Error::from(e),
    })
}

/// An in-memory [`SessionStore`] with the file adapter's recovery semantics: the same
/// base + suffix replay, torn-tail cutting, refusal of a complete unparsed tail, changed
/// detection, writer exclusion, summary ordering and event stream rules, over a map of
/// session id to records instead of a directory. For tests and for proving the boundary.
///
/// The path-shaped fields of [`LoadedSession`] and [`StoreError`] hold
/// `memory://<id>`: they are handles, not files.
#[derive(Debug, Clone, Default)]
pub struct MemorySessionStore {
    state: Arc<Mutex<BTreeMap<String, MemSession>>>,
}

impl MemorySessionStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, MemSession>> {
        self.state.lock().expect("memory session store lock")
    }
}

impl SessionStore for MemorySessionStore {
    fn create(
        &self,
        header: SessionHeader,
    ) -> Result<(String, Box<dyn JournalWriter>), StoreError> {
        let id = header.id.clone();
        if !store::valid_session_id(&id) {
            return Err(StoreError::BadId(id));
        }
        let mut sessions = self.lock();
        if sessions.contains_key(&id) {
            return Err(StoreError::Locked {
                path: memory_path(&id),
            });
        }
        sessions.insert(
            id.clone(),
            MemSession {
                locked: true,
                ..MemSession::default()
            },
        );
        Ok((
            id.clone(),
            Box::new(MemoryJournalWriter {
                state: Arc::clone(&self.state),
                id,
                header: Some(header),
                write_failed: false,
            }),
        ))
    }

    fn resume_locked(
        &self,
        id: &str,
    ) -> Result<(LoadedSession, Box<dyn JournalWriter>), StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let mut sessions = self.lock();
        let session = sessions
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        if session.locked {
            return Err(StoreError::Locked {
                path: memory_path(id),
            });
        }
        let loaded = open_for_write(session, id)?;
        session.locked = true;
        Ok((
            loaded,
            Box::new(MemoryJournalWriter {
                state: Arc::clone(&self.state),
                id: id.to_owned(),
                header: None,
                write_failed: false,
            }),
        ))
    }

    fn resume(&self, id: &str, valid_len: u64) -> Result<Box<dyn JournalWriter>, StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let mut sessions = self.lock();
        let session = sessions
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        if session.locked {
            return Err(StoreError::Locked {
                path: memory_path(id),
            });
        }
        let loaded = open_for_write(session, id)?;
        if loaded.valid_len != valid_len {
            return Err(StoreError::Changed {
                path: memory_path(id),
            });
        }
        session.locked = true;
        Ok(Box::new(MemoryJournalWriter {
            state: Arc::clone(&self.state),
            id: id.to_owned(),
            header: None,
            write_failed: false,
        }))
    }

    fn load(&self, id: &str) -> Result<LoadedSession, StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let sessions = self.lock();
        let session = sessions
            .get(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        load_session(session, id)
    }

    fn summarize(&self, id: &str) -> Result<SessionSummary, StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let sessions = self.lock();
        let session = sessions
            .get(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        summarize_session(session, id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let sessions = self.lock();
        let mut out = Vec::new();
        for (id, session) in sessions.iter() {
            if !session.started() {
                continue;
            }
            match summarize_session(session, id) {
                Ok(summary) => out.push(summary),
                Err(e) => tracing::warn!("skipping {e}"),
            }
        }
        out.sort_by(|a, b| {
            b.last_active
                .cmp(&a.last_active)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(out)
    }

    fn set_title(&self, id: &str, title: Option<&str>) -> Result<SessionSummary, StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let mut sessions = self.lock();
        let session = sessions
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        if !session.started() {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        let title = title.map(store::normalize_title).transpose()?;
        if session.locked {
            return Err(StoreError::Locked {
                path: memory_path(id),
            });
        }
        open_for_write(session, id)?;
        session.lines.push(record_line(
            &Record::Title {
                ts: store::now_ts(),
                title,
            },
            id,
        )?);
        summarize_session(session, id)
    }

    fn delete(&self, id: &str) -> Result<(), StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let mut sessions = self.lock();
        match sessions.get(id) {
            None => return Err(StoreError::NotFound(id.to_owned())),
            Some(session) if !session.started() => {
                return Err(StoreError::NotFound(id.to_owned()));
            }
            Some(session) if session.locked => {
                return Err(StoreError::Locked {
                    path: memory_path(id),
                });
            }
            Some(_) => {}
        }
        sessions.remove(id);
        Ok(())
    }

    fn events(
        &self,
        id: &str,
        journal_started: bool,
    ) -> (u64, Result<Option<Box<dyn EventSink>>, StoreError>) {
        if !store::valid_session_id(id) {
            return (0, Err(StoreError::BadId(id.to_owned())));
        }
        let mut sessions = self.lock();
        if !sessions.contains_key(id) {
            return (0, Err(StoreError::NotFound(id.to_owned())));
        }
        if !journal_started {
            return (
                0,
                Ok(Some(Box::new(MemoryEventSink::created(
                    Arc::clone(&self.state),
                    id.to_owned(),
                )))),
            );
        }
        let session = sessions.get_mut(id).expect("checked above");
        if !session.started() {
            return (0, Err(StoreError::NotFound(id.to_owned())));
        }
        match resume_events(session, id) {
            (last, None) => (
                last,
                Ok(Some(Box::new(MemoryEventSink::resumed(
                    Arc::clone(&self.state),
                    id.to_owned(),
                    last,
                )))),
            ),
            (last, Some(e)) => (last, Err(e)),
        }
    }

    fn read_events(&self, id: &str, after: u64) -> Result<Vec<Event>, StoreError> {
        self.read_events_between(id, EventPos::default(), after, u64::MAX, usize::MAX)
            .map(|(events, _)| events)
    }

    fn read_events_between(
        &self,
        id: &str,
        from: EventPos,
        after: u64,
        before: u64,
        limit: usize,
    ) -> Result<(Vec<Event>, EventPos), StoreError> {
        if !store::valid_session_id(id) {
            return Err(StoreError::BadId(id.to_owned()));
        }
        let sessions = self.lock();
        let session = sessions
            .get(id)
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        if !session.started() {
            return Err(StoreError::NotFound(id.to_owned()));
        }
        let path = memory_path(id);
        let mut out = Vec::new();
        // A line that did not parse: an error only if a complete line follows it.
        let mut bad: Option<(usize, String)> = None;
        let mut pos = from.0;
        let mut n = pos.line;
        let mut offset = pos.offset;
        for line in session.events.lines.iter().skip(pos.line) {
            if out.len() >= limit {
                break;
            }
            n += 1;
            if let Some((line, message)) = bad.take() {
                return Err(StoreError::Corrupt {
                    path,
                    line,
                    message,
                });
            }
            let seq = match serde_json::from_slice::<SeqOnly>(line) {
                Ok(seq) => seq.seq,
                Err(e) => {
                    bad = Some((n, e.to_string()));
                    continue;
                }
            };
            if seq >= before {
                break;
            }
            if seq > after {
                match serde_json::from_slice::<Event>(line) {
                    Ok(event) => out.push(event),
                    Err(e) => {
                        bad = Some((n, e.to_string()));
                        continue;
                    }
                }
            }
            offset += line.len() as u64 + 1;
            pos = EventsPos { offset, line: n };
        }
        Ok((out, EventPos(pos)))
    }
}

/// Continue a session's stored events: `(last seq, why it cannot be continued)`.
///
/// A torn tail is cut; a complete last line that does not parse refuses the writer
/// (nothing is cut then).
fn resume_events(session: &mut MemSession, id: &str) -> (u64, Option<StoreError>) {
    let (mut last, mut bad) = (0, None);
    for (i, line) in session.events.lines.iter().enumerate() {
        match serde_json::from_slice::<SeqOnly>(line) {
            Ok(seq) if bad.is_none() => last = seq.seq,
            Ok(seq) => last = last.max(seq.seq),
            Err(e) => {
                bad.get_or_insert((i + 1, e.to_string()));
            }
        }
    }
    if let Some((line, message)) = bad {
        return (
            last,
            Some(StoreError::Corrupt {
                path: memory_path(id),
                line,
                message,
            }),
        );
    }
    session.events.partial.clear();
    (last, None)
}

/// The memory adapter's [`JournalWriter`]: lazy start (the header first), exact records,
/// and the failure latch of [`SessionWriter`].
#[derive(Debug)]
pub struct MemoryJournalWriter {
    state: Arc<Mutex<BTreeMap<String, MemSession>>>,
    id: String,
    /// Written before the first record of a new session.
    header: Option<SessionHeader>,
    /// A failed write may have left a partial line that only resume can repair.
    write_failed: bool,
}

impl Drop for MemoryJournalWriter {
    fn drop(&mut self) {
        let Ok(mut sessions) = self.state.lock() else {
            return;
        };
        let Some(session) = sessions.get_mut(&self.id) else {
            return;
        };
        session.locked = false;
        // A session that never wrote anything leaves nothing behind, like the file.
        if !session.started() {
            sessions.remove(&self.id);
        }
    }
}

impl MemoryJournalWriter {
    fn write(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        let path = memory_path(&self.id);
        if self.write_failed {
            return Err(StoreError::Io {
                path,
                source: io::Error::other(
                    "an earlier write failed; resume the journal before appending",
                ),
            });
        }
        let mut lines = Vec::with_capacity(2);
        let has_header = self.header.is_some();
        if let Some(header) = &self.header {
            lines.push(record_line(&Record::Session(header.clone()), &self.id)?);
        }
        lines.push(record_line(record, &self.id)?);
        let mut sessions = self.lock();
        let session = sessions
            .get_mut(&self.id)
            .ok_or_else(|| StoreError::NotFound(self.id.clone()))?;
        let failed = if session.fail_next_append {
            session.fail_next_append = false;
            if has_header {
                // The header went through; the record was cut.
                session
                    .lines
                    .push(lines.first().expect("the header line").clone());
            }
            let cut = lines.last().expect("the record line");
            session.partial.extend_from_slice(&cut[..cut.len() / 2]);
            true
        } else {
            session.lines.append(&mut lines);
            false
        };
        drop(sessions);
        if failed {
            self.write_failed = true;
            return Err(StoreError::Io {
                path,
                source: io::Error::other("a write failed"),
            });
        }
        self.header = None;
        // A durable append (`append`) has nothing to flush in memory: there is no disk.
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, MemSession>> {
        self.state.lock().expect("memory session store lock")
    }
}

impl JournalWriter for MemoryJournalWriter {
    fn append(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.write(record)
    }

    fn append_unsynced(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.write(record)
    }

    fn set_title(&mut self, title: Option<&str>) -> Result<SessionSummary, StoreError> {
        let title = title.map(store::normalize_title).transpose()?;
        self.append(&Record::Title {
            ts: store::now_ts(),
            title,
        })?;
        let sessions = self.lock();
        let session = sessions
            .get(&self.id)
            .ok_or_else(|| StoreError::NotFound(self.id.clone()))?;
        summarize_session(session, &self.id)
    }

    fn started(&self) -> bool {
        let sessions = self.lock();
        sessions.get(&self.id).is_some_and(MemSession::started)
    }

    fn sync_target(&mut self) -> Option<Arc<dyn SyncTarget>> {
        // Nothing to flush: there is no disk.
        None
    }
}

/// The memory adapter's [`EventSink`]: [`EventWriter`]'s holding and `seq` rules over
/// in-memory lines.
#[derive(Debug)]
pub struct MemoryEventSink {
    state: Arc<Mutex<BTreeMap<String, MemSession>>>,
    id: String,
    /// The journal has not started: events are held, not written.
    holding: bool,
    /// Lines of the events before the journal started.
    held: Vec<Vec<u8>>,
    /// `seq` of the last of them.
    held_last: u64,
    /// `seq` of the last event written.
    written: u64,
    /// The events file is replaced by the first write (a new stream over an old one).
    fresh: bool,
}

impl MemoryEventSink {
    fn created(state: Arc<Mutex<BTreeMap<String, MemSession>>>, id: String) -> Self {
        Self {
            state,
            id,
            holding: true,
            held: Vec::new(),
            held_last: 0,
            written: 0,
            fresh: true,
        }
    }

    fn resumed(state: Arc<Mutex<BTreeMap<String, MemSession>>>, id: String, last: u64) -> Self {
        Self {
            state,
            id,
            holding: false,
            held: Vec::new(),
            held_last: 0,
            written: last,
            fresh: false,
        }
    }

    /// Append one line to the events in the store.
    fn store_line(&mut self, line: Vec<u8>) -> Result<(), StoreError> {
        let mut sessions = self.state.lock().expect("memory session store lock");
        let session = sessions
            .get_mut(&self.id)
            .ok_or_else(|| StoreError::NotFound(self.id.clone()))?;
        if self.fresh {
            session.events.lines.clear();
            session.events.partial.clear();
            self.fresh = false;
        }
        session.events.lines.push(line);
        Ok(())
    }
}

impl EventSink for MemoryEventSink {
    fn begin(&mut self) -> Result<(), StoreError> {
        if !self.holding {
            return Ok(());
        }
        self.holding = false;
        if self.held.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.held);
        let last = self.held_last;
        for line in held {
            self.store_line(line)?;
        }
        self.written = last;
        Ok(())
    }

    fn write(&mut self, event: &Event) -> Result<usize, StoreError> {
        let line = serde_json::to_vec(event).map_err(|e| StoreError::Io {
            path: memory_path(&self.id),
            source: io::Error::from(e),
        })?;
        let len = line.len() + 1;
        if self.holding {
            self.held.push(line);
            self.held_last = event.seq;
            return Ok(len);
        }
        self.store_line(line)?;
        self.written = event.seq;
        Ok(len)
    }

    fn written(&self) -> u64 {
        self.written
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::cost::UsageTotals;
    use crate::engine::{EventKind, TurnOutcome, TurnTimings};
    use crate::llm::Usage;
    use crate::store::{ProviderMove, SessionSpec, StepRecord, TurnRecord};

    fn header(id: &str) -> SessionHeader {
        SessionHeader::new(
            id,
            "fake-model",
            "sys",
            SessionSpec {
                dir: "/home/dev/app".into(),
                template: "base".into(),
                backend: "docker".into(),
                ..SessionSpec::default()
            },
        )
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn turn(n: u64, base: usize, messages: Vec<Value>) -> Record<'static> {
        turn_at(&store::now_ts(), n, base, messages)
    }

    fn turn_at(ts: &str, n: u64, base: usize, messages: Vec<Value>) -> Record<'static> {
        Record::Turn(TurnRecord {
            ts: ts.to_owned(),
            started: ts.to_owned(),
            turn: n,
            model: "fake-model".into(),
            base,
            messages: Cow::Owned(messages),
            outcome: TurnOutcome::Done,
            in_flight: None,
            usage: Usage::default(),
            totals: UsageTotals::default(),
            timings: TurnTimings::default(),
        })
    }

    fn step(turn: u64, n: u32, base: usize, messages: Vec<Value>) -> Record<'static> {
        Record::Step(StepRecord {
            ts: store::now_ts(),
            turn,
            step: n,
            model: "fake-model".into(),
            base,
            messages: Cow::Owned(messages),
            totals: UsageTotals::default(),
            compaction: None,
            provider: None,
        })
    }

    fn event(seq: u64) -> Event {
        Event {
            session: Arc::from("s1"),
            seq,
            at: Duration::ZERO,
            kind: EventKind::TextDelta {
                text: format!("delta {seq}"),
            },
        }
    }

    fn seqs(events: &[Event]) -> Vec<u64> {
        events.iter().map(|e| e.seq).collect()
    }

    /// Append raw journal bytes, as another process (or a crash) would.
    fn raw(store: &MemorySessionStore, id: &str, bytes: &[u8]) {
        let mut sessions = store.state.lock().unwrap();
        let session = sessions.get_mut(id).unwrap();
        let mut rest = bytes;
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
            session.lines.push(rest[..nl].to_vec());
            rest = &rest[nl + 1..];
        }
        session.partial.extend_from_slice(rest);
    }

    /// Append raw event bytes, as another process (or a crash) would.
    fn raw_events(store: &MemorySessionStore, id: &str, bytes: &[u8]) {
        let mut sessions = store.state.lock().unwrap();
        let session = sessions.get_mut(id).unwrap();
        let mut rest = bytes;
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
            session.events.lines.push(rest[..nl].to_vec());
            rest = &rest[nl + 1..];
        }
        session.events.partial.extend_from_slice(rest);
    }

    #[test]
    fn memory_journal_starts_lazily_and_replays_like_a_file() {
        let store = MemorySessionStore::new();
        assert!(store.list().unwrap().is_empty());
        let (id, mut writer) = store.create(header("s1")).unwrap();
        assert_eq!(id, "s1");
        assert!(!writer.started());
        assert!(matches!(store.load("s1"), Err(StoreError::NotFound(_))));

        // One writer per id, and only it may change the session.
        assert!(matches!(
            store.create(header("s1")),
            Err(StoreError::Locked { .. })
        ));
        assert!(matches!(
            store.resume_locked("s1"),
            Err(StoreError::Locked { .. })
        ));
        // Nothing is on disk yet: delete is NotFound, as for the file adapter.
        assert!(matches!(store.delete("s1"), Err(StoreError::NotFound(_))));

        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        assert!(writer.started());
        // Once the journal exists, a live writer holds its lock.
        assert!(matches!(store.delete("s1"), Err(StoreError::Locked { .. })));
        let loaded = store.load("s1").unwrap();
        assert_eq!(loaded.messages, [user("a")]);
        assert_eq!((loaded.turns, loaded.header.id.as_str()), (1, "s1"));

        // Dropping the writer frees the id.
        drop(writer);
        let (loaded, mut writer) = store.resume_locked("s1").unwrap();
        assert_eq!(loaded.turns, 1);
        writer.append(&turn(2, 1, vec![user("b")])).unwrap();
        drop(writer);
        assert_eq!(store.list().unwrap()[0].turns, 2);
        assert_eq!(store.load("s1").unwrap().messages, [user("a"), user("b")]);

        // A session that never wrote leaves nothing behind.
        let (_, writer) = store.create(header("s2")).unwrap();
        drop(writer);
        assert!(matches!(store.load("s2"), Err(StoreError::NotFound(_))));
        store.create(header("s2")).unwrap();
    }

    #[test]
    fn memory_replay_applies_bases_turns_resets_specs_and_titles() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer
            .append(&turn(1, 0, vec![user("a"), user("b")]))
            .unwrap();
        // A turn that rewrote message 1 and added one.
        writer
            .append(&turn(2, 1, vec![user("B"), user("c")]))
            .unwrap();
        // A step of turn 3 leaves the journal cut in that turn; its turn record ends it.
        writer
            .append_unsynced(&step(3, 1, 3, vec![user("d")]))
            .unwrap();
        assert_eq!(store.load("s1").unwrap().cut_turn, Some(3));
        writer.append(&turn(3, 4, vec![])).unwrap();
        let loaded = store.load("s1").unwrap();
        assert_eq!(
            loaded.messages,
            [user("a"), user("B"), user("c"), user("d")]
        );
        assert_eq!((loaded.turns, loaded.cut_turn), (3, None));

        // Reset forgets the conversation.
        writer
            .append(&Record::Reset {
                ts: store::now_ts(),
            })
            .unwrap();
        assert!(store.load("s1").unwrap().messages.is_empty());

        // The last spec and title win; the header keeps the first spec.
        let moved = SessionSpec {
            dir: "/home/dev/moved".into(),
            ..SessionSpec::default()
        };
        writer
            .append(&Record::Spec {
                ts: store::now_ts(),
                spec: moved.clone(),
            })
            .unwrap();
        writer.set_title(Some("First")).unwrap();
        let titled = writer.set_title(Some("Second")).unwrap();
        assert_eq!(titled.title.as_deref(), Some("Second"));
        let loaded = store.load("s1").unwrap();
        assert_eq!(loaded.spec, moved);
        assert_ne!(loaded.header.spec, moved);
        assert_eq!(
            store.summarize("s1").unwrap().title.as_deref(),
            Some("Second")
        );

        // A step that moves the provider rewrites the header for the replay.
        let mut provider_step = match step(4, 1, 0, vec![user("e")]) {
            Record::Step(step) => step,
            _ => unreachable!(),
        };
        provider_step.provider = Some(ProviderMove {
            provider: "chatgpt".into(),
            base_url: "https://example.test".into(),
        });
        writer
            .append_unsynced(&Record::Step(provider_step))
            .unwrap();
        let loaded = store.load("s1").unwrap();
        assert_eq!(loaded.header.provider, "chatgpt");
        assert_eq!(loaded.header.base_url, "https://example.test");

        // A base past the end is corruption, not something to guess around.
        writer.append(&turn(5, 99, vec![])).unwrap();
        assert!(matches!(store.load("s1"), Err(StoreError::Corrupt { .. })));
    }

    #[test]
    fn memory_resume_cuts_a_torn_tail_and_refuses_an_unparsed_one() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        drop(writer);

        // A torn tail (a write cut by a crash) is not read, and resume cuts it.
        raw(&store, "s1", b"{\"type\":\"turn\",\"ts\":");
        let loaded = store.load("s1").unwrap();
        assert!(loaded.truncated && !loaded.unparsed_tail);
        let mut writer = store.resume("s1", loaded.valid_len).unwrap();
        writer.append(&turn(2, 1, vec![user("b")])).unwrap();
        drop(writer);
        assert_eq!(store.load("s1").unwrap().messages, [user("a"), user("b")]);

        // A complete last line that does not parse is refused, and nothing is cut.
        raw(&store, "s1", b"not a record\n");
        let loaded = store.load("s1").unwrap();
        assert!(loaded.unparsed_tail);
        let lines = store.state.lock().unwrap()["s1"].lines.len();
        assert!(matches!(
            store.resume("s1", loaded.valid_len),
            Err(StoreError::Corrupt { .. })
        ));
        assert_eq!(store.state.lock().unwrap()["s1"].lines.len(), lines);
    }

    #[test]
    fn memory_resume_reports_changed_when_the_journal_grew() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        drop(writer);
        let seen = store.load("s1").unwrap().valid_len;

        let (_, mut writer) = store.resume_locked("s1").unwrap();
        writer.append(&turn(2, 1, vec![user("b")])).unwrap();
        drop(writer);

        assert!(matches!(
            store.resume("s1", seen),
            Err(StoreError::Changed { .. })
        ));
        // The length now resumes.
        let now = store.load("s1").unwrap().valid_len;
        store.resume("s1", now).unwrap();
    }

    #[test]
    fn memory_a_failed_append_latches_until_resume() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        store
            .state
            .lock()
            .unwrap()
            .get_mut("s1")
            .unwrap()
            .fail_next_append = true;

        assert!(writer.append(&turn(2, 0, vec![user("b")])).is_err());
        // A failed write may have left a partial line: the same writer refuses more.
        assert!(writer.append(&turn(3, 0, vec![user("c")])).is_err());
        assert!(writer.set_title(Some("t")).is_err());
        drop(writer);

        let loaded = store.load("s1").unwrap();
        assert_eq!(loaded.messages, [user("a")]);
        assert!(loaded.truncated, "the cut record is a torn tail");

        // Resuming cuts the torn tail; the writer works again.
        let mut writer = store.resume("s1", loaded.valid_len).unwrap();
        writer.append(&turn(2, 1, vec![user("b")])).unwrap();
        drop(writer);
        assert_eq!(store.load("s1").unwrap().messages, [user("a"), user("b")]);
    }

    #[test]
    fn memory_titles_and_deletion_respect_the_writer_lock() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        assert!(matches!(
            store.set_title("s1", Some("locked")),
            Err(StoreError::Locked { .. })
        ));
        assert!(matches!(store.delete("s1"), Err(StoreError::Locked { .. })));
        drop(writer);

        assert!(matches!(
            store.set_title("s1", Some("a\nb")),
            Err(StoreError::BadTitle(_))
        ));
        let titled = store.set_title("s1", Some("  A title  ")).unwrap();
        assert_eq!(titled.title.as_deref(), Some("A title"));
        assert_eq!(store.load("s1").unwrap().title.as_deref(), Some("A title"));
        assert_eq!(store.summarize("s1").unwrap(), titled);
        assert_eq!(store.set_title("s1", None).unwrap().title, None);

        store.delete("s1").unwrap();
        assert!(matches!(store.load("s1"), Err(StoreError::NotFound(_))));
        assert!(matches!(store.delete("s1"), Err(StoreError::NotFound(_))));
        assert!(matches!(
            store.set_title("s1", None),
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(store.delete("../s1"), Err(StoreError::BadId(_))));
    }

    #[test]
    fn memory_listing_is_newest_first() {
        let store = MemorySessionStore::new();
        for (id, ts) in [
            ("old", "2026-01-01T00:00:00.000Z"),
            ("new", "2026-02-01T00:00:00.000Z"),
        ] {
            let (_, mut writer) = store.create(header(id)).unwrap();
            writer.append(&turn_at(ts, 1, 0, vec![user("x")])).unwrap();
            // The live session is listed too.
            assert!(store.list().unwrap().iter().any(|s| s.id == id));
            drop(writer);
        }
        let ids: Vec<String> = store.list().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["new", "old"]);
    }

    #[test]
    fn memory_events_are_held_until_the_journal_starts() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        let (last, sink) = store.events("s1", false);
        assert_eq!(last, 0);
        let mut sink = sink.unwrap().unwrap();
        sink.write(&event(1)).unwrap();
        sink.write(&event(2)).unwrap();
        assert_eq!(sink.written(), 0, "held, not written");

        // The first record starts the journal: the held events are written first.
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        sink.begin().unwrap();
        assert_eq!(sink.written(), 2);
        assert_eq!(seqs(&store.read_events("s1", 0).unwrap()), [1, 2]);

        // A resumed sink goes on after them.
        drop(sink);
        let (last, sink) = store.events("s1", true);
        assert_eq!(last, 2);
        let mut sink = sink.unwrap().unwrap();
        sink.write(&event(3)).unwrap();
        drop(sink);
        assert_eq!(seqs(&store.read_events("s1", 1).unwrap()), [2, 3]);
    }

    #[test]
    fn memory_event_reads_honor_after_before_limit_and_positions() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        drop(writer);
        let (_, sink) = store.events("s1", true);
        let mut sink = sink.unwrap().unwrap();
        for seq in 1..=5 {
            sink.write(&event(seq)).unwrap();
        }
        sink.write(&event(9)).unwrap();
        drop(sink);

        assert_eq!(seqs(&store.read_events("s1", 5).unwrap()), [9]);
        let (events, pos) = store
            .read_events_between("s1", EventPos::default(), 0, 4, 2)
            .unwrap();
        assert_eq!(seqs(&events), [1, 2]);
        let (events, pos) = store.read_events_between("s1", pos, 0, 4, 2).unwrap();
        assert_eq!(seqs(&events), [3]);
        let (events, at_before) = store.read_events_between("s1", pos, 0, 4, 2).unwrap();
        assert!(events.is_empty(), "seq 4 is at `before`");
        assert_eq!(at_before, pos, "a read at `before` does not move");

        // A complete last line that does not parse is not read; one before a
        // complete line is an error.
        raw_events(&store, "s1", b"not json\n");
        assert_eq!(
            seqs(&store.read_events("s1", 0).unwrap()),
            [1, 2, 3, 4, 5, 9]
        );
        raw_events(&store, "s1", b"{\"seq\":10}\n");
        assert!(matches!(
            store.read_events("s1", 0),
            Err(StoreError::Corrupt { .. })
        ));
    }

    #[test]
    fn memory_events_resume_cuts_a_torn_tail_and_refuses_a_complete_bad_line() {
        let store = MemorySessionStore::new();
        let (_, mut writer) = store.create(header("s1")).unwrap();
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        drop(writer);
        let (_, sink) = store.events("s1", true);
        let mut sink = sink.unwrap().unwrap();
        sink.write(&event(1)).unwrap();
        sink.write(&event(2)).unwrap();
        drop(sink);

        raw_events(&store, "s1", b"{\"seq\":3");
        let (last, sink) = store.events("s1", true);
        assert_eq!(last, 2);
        assert!(sink.unwrap().is_some());
        assert!(store.state.lock().unwrap()["s1"].events.partial.is_empty());

        raw_events(&store, "s1", b"garbage\n");
        let (last, sink) = store.events("s1", true);
        assert_eq!(last, 2);
        assert!(matches!(sink, Err(StoreError::Corrupt { .. })));
        assert_eq!(store.state.lock().unwrap()["s1"].events.lines.len(), 3);
    }

    #[test]
    fn the_file_store_wraps_the_journal_and_its_events() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().join("sessions"));
        let (id, mut writer) = store.create(header("s1")).unwrap();
        assert_eq!(id, "s1");
        let (last, sink) = store.events("s1", false);
        assert_eq!(last, 0);
        let mut sink = sink.unwrap().unwrap();
        sink.write(&event(1)).unwrap();
        assert_eq!(sink.written(), 0, "held until the journal starts");
        writer.append(&turn(1, 0, vec![user("a")])).unwrap();
        sink.begin().unwrap();
        assert_eq!(sink.written(), 1);
        assert!(matches!(
            store.create(header("s1")),
            Err(StoreError::Locked { .. })
        ));
        drop((sink, writer));

        let (loaded, writer) = store.resume_locked("s1").unwrap();
        assert_eq!(loaded.messages, [user("a")]);
        let (last, sink) = store.events("s1", true);
        assert_eq!(last, 1);
        let mut sink = sink.unwrap().unwrap();
        sink.write(&event(2)).unwrap();
        drop((sink, writer));
        assert_eq!(seqs(&store.read_events("s1", 0).unwrap()), [1, 2]);
        assert_eq!(store.list().unwrap()[0].turns, 1);
    }
}
