//! The session store: one append-only JSONL journal per session, holding the exact API
//! messages (thinking blocks with their signatures, images with their bytes), so a session
//! can be resumed in a new sandbox.
//!
//! `<state root>/agent/sessions/<session id>.jsonl`, directory `0700`, files `0600`. One
//! [`Record`] per line:
//!
//! - `session`: the header, always the first line: id, model, system prompt and the
//!   [`SessionSpec`] (template, backend, mounts, ...) a resume needs to rebuild the sandbox.
//! - `step`: written during a turn, each time the history reaches a state worth keeping:
//!   after every assistant message, and after every round of tool results. It carries the
//!   change since the last record as `base` + `messages`: keep the first `base` messages,
//!   replace everything after them with `messages`. A plain step has `base` = the previous
//!   length; one that rewrote earlier messages (image elision, a rejected image) has a
//!   smaller `base`. Also the running usage totals, so a crash loses no cost either.
//! - `turn`: written once per user turn, when it ends: what the steps have not written yet
//!   (usually nothing; after a rollback a smaller `base`), in the same `base` + `messages`
//!   form, with the outcome, the turn's usage, the running totals and the timing marks.
//! - `reset`: the conversation was forgotten.
//! - `spec`: the session was resumed with another [`SessionSpec`] (other mounts, another
//!   template); the last one is the session's.
//! - `title`: an explicit title was set or cleared.
//! - `end`: the session was closed (a resumed session has one per run).
//!
//! A record counts once its newline is in the file. A crash can only leave an incomplete
//! last line, which [`load`] drops. A process that dies in the middle of a turn therefore
//! leaves every finished step of it: the session resumes with the assistant messages and
//! the tool rounds that completed, and a round that was running is answered as interrupted
//! by the engine that resumes it.
//!
//! How durable a record is: `turn`, `reset`, `spec`, `title` and `end` records are followed by
//! `fdatasync` before the engine goes on. A `step` record is one `write`, which is what
//! survives the death of the process (the common case: a kill, a crash), and its
//! `fdatasync` runs off the engine's task ([`BackgroundSync`]): at once when the last one
//! is [`SYNC_INTERVAL`] old, else that long after it. So a power cut can cost the last
//! step or two, and the turn loop never waits for a disk.
//!
//! Listings use a bounded summary sidecar (`<id>.meta.json`, mode `0600`), rewritten with
//! every record but `step` and stamped with the journal's length. The journal remains
//! authoritative: a missing or unreadable summary, or one written for a journal of another
//! length (steps of a turn that was killed, records of an older crab), falls back
//! to reading the journal, and resuming the session rewrites it.
//!
//! The session's events ([`crate::engine::Event`]) are kept beside the journal, in
//! `<id>.events` (`0600`): one JSON line per event, in `seq` order, a resumed session's
//! continuing the numbers. Apart from the journal, so that resuming and listing never read
//! the stream of text deltas. The file appears with the journal (never without it: a session
//! that never finished a turn leaves neither), is written by the engine ([`EventWriter`]) while it holds
//! the journal's lock, and is read with [`read_events`]. Each event is one `write`; `fdatasync` follows `turn_finished` and
//! `closed`. As in the journal, a crash can only leave an incomplete last line.
//!
//! This module names no backend and no terminal: the engine writes through
//! [`SessionWriter`] and [`EventWriter`], front ends read with [`load`], [`list`] and
//! [`read_events`].

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cost::UsageTotals;
use crate::engine::{Event, EventKind, InFlight, TurnOutcome, TurnTimings};
use crate::llm::Usage;
use crate::ports::store::SyncTarget;

/// Journal format version, in the header. Version 2 added the `step` record; a journal of
/// version 1 is read as it is and continued with `step` records.
pub const FORMAT_VERSION: u32 = 2;

/// The oldest format version [`load`] reads.
pub const OLDEST_FORMAT_VERSION: u32 = 1;
pub const MAX_META_BYTES: u64 = 16 * 1024;
pub const MAX_TITLE_CHARS: usize = 200;

/// `<state root>/agent/sessions`.
#[must_use]
pub fn sessions_dir(state_root: &Path) -> PathBuf {
    state_root.join("agent").join("sessions")
}

/// `<dir>/<id>.jsonl`.
#[must_use]
pub fn journal_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

/// `<dir>/<id>.meta.json`.
#[must_use]
pub fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.meta.json"))
}

/// The summary file beside a journal.
#[must_use]
pub fn meta_path_for_journal(journal: &Path) -> PathBuf {
    journal.with_extension("meta.json")
}

/// `<dir>/<id>.events`: the session's events. Not a `.jsonl` file, so [`list`] passes it.
#[must_use]
pub fn events_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.events"))
}

/// The events file beside a journal (`<id>.jsonl` → `<id>.events`).
#[must_use]
pub fn events_path_for_journal(journal: &Path) -> PathBuf {
    journal.with_extension("events")
}

/// `20261123-145501-1a2b3c`.
#[must_use]
pub fn new_session_id() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        &id[..6]
    )
}

/// Session ids are file names: letters, digits, `-` and `_` only.
#[must_use]
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Wall-clock time of a record: RFC 3339, UTC, milliseconds (`2026-12-02T10:15:00.123Z`).
/// Strings in this format sort in time order.
#[must_use]
pub fn now_ts() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// What a mount is backed by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MountSource {
    /// The session's own persistent workspace (`-w`): created when missing.
    Primary { workspace: String },
    /// An existing workspace, by name or id.
    Workspace { workspace: String },
    /// A host directory (canonical path).
    Host { host: PathBuf },
}

/// One mount of a session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MountSpec {
    #[serde(flatten)]
    pub source: MountSource,
    pub guest: PathBuf,
    pub read_only: bool,
}

impl std::fmt::Display for MountSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = if self.read_only { "ro" } else { "rw" };
        match &self.source {
            MountSource::Primary { workspace } | MountSource::Workspace { workspace } => {
                write!(
                    f,
                    "workspace `{workspace}` at {} ({mode})",
                    self.guest.display()
                )
            }
            MountSource::Host { host } => {
                write!(f, "{} at {} ({mode})", host.display(), self.guest.display())
            }
        }
    }
}

/// Do two mount lists describe the same mounts (order aside)?
#[must_use]
pub fn same_mounts(a: &[MountSpec], b: &[MountSpec]) -> bool {
    let sorted = |m: &[MountSpec]| {
        let mut v = m.to_vec();
        v.sort();
        v
    };
    sorted(a) == sorted(b)
}

/// What a resume needs to rebuild the sandbox of a session. Stored in the header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSpec {
    /// Host directory the session was started from.
    pub dir: PathBuf,
    pub template: String,
    pub backend: String,
    /// The network policy, when one was asked for (else the template's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The working directory, when one was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Published guest ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    pub mounts: Vec<MountSpec>,
}

/// The first line of a journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeader {
    /// [`FORMAT_VERSION`].
    pub v: u32,
    pub id: String,
    /// When the session was created.
    pub ts: String,
    pub model: String,
    /// The provider the session runs on (`anthropic`, `opencode-go`, ...; `opencode` in older journals). Empty in journals
    /// written before it was recorded (those ran on Anthropic) and for test doubles.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// The provider's base URL. Never a credential.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// The system prompt of the first run (a resume writes its own prompt, not this one).
    pub system: String,
    pub spec: SessionSpec,
}

impl SessionHeader {
    #[must_use]
    pub fn new(id: &str, model: &str, system: &str, spec: SessionSpec) -> Self {
        Self {
            v: FORMAT_VERSION,
            id: id.to_owned(),
            ts: now_ts(),
            model: model.to_owned(),
            provider: String::new(),
            base_url: String::new(),
            system: system.to_owned(),
            spec,
        }
    }

    /// Record which provider the session runs on.
    #[must_use]
    pub fn with_provider(mut self, name: &str, base_url: &str) -> Self {
        self.provider = name.to_owned();
        self.base_url = base_url.to_owned();
        self
    }
}

/// One finished user turn and what it did to the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRecord<'a> {
    /// When the turn ended.
    pub ts: String,
    /// When the prompt was accepted.
    pub started: String,
    /// Turn number, from 1, counted across resumes.
    pub turn: u64,
    /// Model the requests were sent with.
    pub model: String,
    /// Messages of the history before this record that stay as they are.
    pub base: usize,
    /// The exact API messages that follow them.
    pub messages: Cow<'a, [Value]>,
    pub outcome: TurnOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<InFlight>,
    /// Token usage of this turn.
    pub usage: Usage,
    /// Usage of the whole session so far, per served model.
    pub totals: UsageTotals,
    pub timings: TurnTimings,
}

/// A state the history reached inside a turn, and how it differs from the record before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord<'a> {
    pub ts: String,
    /// The turn this belongs to.
    pub turn: u64,
    /// The model request of the turn it follows (0: written outside a turn).
    pub step: u32,
    /// Model the requests are sent with.
    pub model: String,
    /// Messages of the history before this record that stay as they are.
    pub base: usize,
    /// The exact API messages that follow them.
    pub messages: Cow<'a, [Value]>,
    /// Usage of the whole session so far, per served model.
    pub totals: UsageTotals,
    /// Set when this record is a compaction: `messages` then is the conversation after it
    /// (the summary and the messages that were kept), so replaying the journal gives the
    /// compacted conversation without asking a model again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Compaction>,
    /// Set when the session moved to another provider here (a `codex` session resumed on
    /// `chatgpt`): from this record on, the session is the provider's, as if its header
    /// named it. `messages` is then the history as the new provider is sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderMove>,
}

/// A session's move to another provider ([`StepRecord::provider`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMove {
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
}

/// What a compaction did, for the record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    /// `auto`, `manual` or `overflow`.
    pub reason: String,
    #[serde(default)]
    pub method: crate::engine::CompactMethod,
    pub messages_before: usize,
    pub messages_after: usize,
    /// Tokens the conversation took before and after (partly estimated).
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// One line of a journal. Every record carries a wall-clock `ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record<'a> {
    Session(SessionHeader),
    Step(StepRecord<'a>),
    Turn(TurnRecord<'a>),
    Reset {
        ts: String,
    },
    Spec {
        ts: String,
        spec: SessionSpec,
    },
    Title {
        ts: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    End {
        ts: String,
        turns: u64,
        totals: UsageTotals,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("no stored session `{0}`")]
    NotFound(String),
    #[error("`{0}` is not a session id (letters, digits, `-` and `_`)")]
    BadId(String),
    #[error("invalid session title: {0}")]
    BadTitle(String),
    /// A running session that has no journal: started without one, or its saving stopped
    /// after a write failed.
    #[error("session `{0}` is not being saved")]
    NotSaved(String),
    #[error("session journal {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("session journal {}: line {line}: {message}", path.display())]
    Corrupt {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("session journal {} is in use by another crab", path.display())]
    Locked { path: PathBuf },
    #[error(
        "session journal {} was written by another crab while it was being resumed; try again",
        path.display()
    )]
    Changed { path: PathBuf },
}

impl StoreError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

/// Trim surrounding whitespace and validate a stored title.
pub fn normalize_title(raw: &str) -> Result<String, StoreError> {
    let title = raw.trim();
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(StoreError::BadTitle(
            "control characters are not allowed".into(),
        ));
    }
    if title.is_empty() {
        return Err(StoreError::BadTitle("a title cannot be empty".into()));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(StoreError::BadTitle(format!(
            "a title cannot exceed {MAX_TITLE_CHARS} characters"
        )));
    }
    Ok(title.to_owned())
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// A journal's open file and its `flock`, unlocked explicitly (`LOCK_UN`) when dropped,
/// before the file closes.
///
/// A `flock` belongs to the open file description, not to the descriptor. A process
/// spawned by any thread (the agent runs commands) gets a copy of every descriptor, and
/// keeps it until its `exec` closes the `O_CLOEXEC` ones. Closing our own descriptor alone
/// would leave the journal locked through that copy, so resuming a session just closed
/// could fail with [`StoreError::Locked`]. The unlock releases it whoever holds a copy.
#[derive(Debug)]
struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // Best effort: Drop cannot report errors; closing still releases the lock once
        // every copy of the descriptor is gone. Unlocking a file system without locks is a
        // harmless error.
        let _ = self.0.unlock();
    }
}

fn open_append(path: &Path) -> Result<FileLock, StoreError> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir).map_err(|e| StoreError::io(path, e))?;
    }
    let mut opts = OpenOptions::new();
    opts.create_new(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|e| StoreError::io(path, e))?;
    match file.try_lock() {
        Ok(()) => Ok(FileLock(file)),
        Err(fs::TryLockError::WouldBlock) => Err(StoreError::Locked {
            path: path.to_owned(),
        }),
        // A file system without locks: one writer is then the user's business.
        Err(fs::TryLockError::Error(_)) => Ok(FileLock(file)),
    }
}

/// The one writer of a journal. The engine owns it.
///
/// A new session's file is created with its first record, so a session that never finished
/// a turn leaves nothing behind.
#[derive(Debug)]
pub struct SessionWriter {
    path: PathBuf,
    file: Option<FileLock>,
    /// Written before the first record of a new session.
    header: Option<SessionHeader>,
    summary: SessionSummary,
    /// A failed write may have left a partial line that only locked resume can repair.
    write_failed: bool,
    /// See [`Self::sync_file`].
    dup: Option<Arc<File>>,
}

/// The shortest time between two background `fdatasync`s of a journal. A write to a file
/// can wait for an `fdatasync` of it that is under way, so they are kept apart: steps that
/// are seconds apart (a model request in between) are each flushed at once, a burst of
/// faster ones is flushed together.
pub const SYNC_INTERVAL: Duration = Duration::from_millis(250);

/// Flushes a journal to the disk off the task that writes it.
///
/// [`Self::request`] returns at once. The flush runs on a blocking thread, immediately when
/// the last one was at least [`SYNC_INTERVAL`] ago, else when that time is over; requests
/// made in between are covered by the same flush. [`Self::stop`] returns once no flush is
/// running, so the file's lock is then held by its writer alone.
#[derive(Debug)]
pub struct BackgroundSync {
    tx: Option<tokio::sync::mpsc::UnboundedSender<Arc<dyn SyncTarget>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl BackgroundSync {
    /// Start the worker. Must be called inside a Tokio runtime.
    #[must_use]
    pub fn start() -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Arc<dyn SyncTarget>>();
        let task = tokio::spawn(async move {
            let mut last: Option<tokio::time::Instant> = None;
            while let Some(mut file) = rx.recv().await {
                if let Some(due) = last.map(|t| t + SYNC_INTERVAL) {
                    loop {
                        tokio::select! {
                            () = tokio::time::sleep_until(due) => break,
                            next = rx.recv() => match next {
                                Some(f) => file = f,
                                // Stopped: the writer flushes what is left itself.
                                None => return,
                            },
                        }
                    }
                }
                while let Ok(f) = rx.try_recv() {
                    file = f;
                }
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = file.sync_data();
                })
                .await;
                last = Some(tokio::time::Instant::now());
            }
        });
        Self {
            tx: Some(tx),
            task: Some(task),
        }
    }

    /// Ask for what was written to `target` so far to be flushed.
    pub fn request(&self, target: Arc<dyn SyncTarget>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(target);
        }
    }

    /// Stop: a flush that is running is waited for, one that is only due is dropped.
    pub async fn stop(&mut self) {
        self.tx = None;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl SessionWriter {
    /// The writer of a new session. Nothing is written yet.
    #[must_use]
    pub fn create(path: &Path, header: SessionHeader) -> Self {
        Self {
            path: path.to_owned(),
            file: None,
            summary: SessionSummary::from_header(&header),
            write_failed: false,
            header: Some(header),
            dup: None,
        }
    }

    /// Continue the journal [`load`] read: an incomplete last line (everything after
    /// `valid_len`) is cut off first. The file is locked: a second writer is refused.
    ///
    /// `valid_len` is what an earlier [`load`] saw, read without the lock. If the journal
    /// holds other complete records by now (another process wrote it in between), nothing is
    /// cut and the resume fails with [`StoreError::Changed`]: load again. Prefer
    /// [`Self::resume_locked`], which reads under the lock in the first place.
    pub fn resume(path: &Path, valid_len: u64) -> Result<Self, StoreError> {
        let (loaded, writer) = Self::resume_locked(path)?;
        if loaded.valid_len != valid_len {
            return Err(StoreError::Changed {
                path: path.to_owned(),
            });
        }
        Ok(writer)
    }

    /// Lock the journal, then read it: what is returned is what the file holds while no
    /// other `crab` can write it. Only an incomplete last line (a write cut by a crash)
    /// is removed. A complete last line that does not parse is not a torn write (a record is
    /// one write that ends with its newline): it is a record of a newer version, or damage,
    /// and the session is refused rather than cut.
    pub fn resume_locked(path: &Path) -> Result<(LoadedSession, Self), StoreError> {
        let file = lock_existing(path, false)?;
        let loaded = load(path)?;
        let len = file
            .0
            .metadata()
            .map_err(|e| StoreError::io(path, e))?
            .len();
        if len > loaded.valid_len {
            if loaded.unparsed_tail {
                return Err(StoreError::Corrupt {
                    path: path.to_owned(),
                    line: loaded.records + 1,
                    message: "the last record is complete but not understood (written by a \
                              newer crab, or damaged); the session is not continued, so \
                              that nothing is cut off"
                        .into(),
                });
            }
            file.0
                .set_len(loaded.valid_len)
                .map_err(|e| StoreError::io(path, e))?;
        }
        let summary = SessionSummary::from_loaded(&loaded);
        let writer = Self {
            path: path.to_owned(),
            file: Some(file),
            header: None,
            summary,
            write_failed: false,
            dup: None,
        };
        // A summary written before steps (a killed turn) or before another writer appended
        // (an older crab) describes a shorter journal: replace it.
        let journal_len = len.min(loaded.valid_len);
        if read_summary(
            &meta_path_for_journal(path),
            &writer.summary.id,
            journal_len,
        )
        .is_none()
        {
            writer.publish_summary();
        }
        Ok((loaded, writer))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Has anything been written (is there a file)?
    #[must_use]
    pub fn started(&self) -> bool {
        self.file.is_some()
    }

    /// Append one record: a single write of the whole line, then `fdatasync`.
    pub fn append(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.write(record, true)
    }

    /// Append one record with a single write of the whole line and no `fdatasync`: it is in
    /// the file for every reader and outlives this process, but not yet a power cut. For
    /// records written on a hot path; flush it off that path ([`BackgroundSync`]).
    pub fn append_unsynced(&mut self, record: &Record<'_>) -> Result<(), StoreError> {
        self.write(record, false)
    }

    /// A second handle on the journal's open file, for flushing it from another thread
    /// ([`BackgroundSync`]). The lock is released when this writer drops, even while a
    /// clone of the handle lives on. `None` when nothing was written yet.
    pub fn sync_file(&mut self) -> Option<Arc<File>> {
        if self.dup.is_none() {
            self.dup = self.file.as_ref()?.0.try_clone().ok().map(Arc::new);
        }
        self.dup.clone()
    }

    /// Append a durable title change and return the updated summary.
    pub fn set_title(&mut self, title: Option<&str>) -> Result<SessionSummary, StoreError> {
        self.write_title(title.map(normalize_title).transpose()?)
    }

    fn write_title(&mut self, title: Option<String>) -> Result<SessionSummary, StoreError> {
        self.append(&Record::Title {
            ts: now_ts(),
            title,
        })?;
        Ok(self.summary.clone())
    }

    /// Write the summary with the journal's current length, so a reader can tell when the
    /// journal has grown past it (steps, or another writer).
    fn publish_summary(&self) {
        let path = meta_path_for_journal(&self.path);
        let journal_len = match self.file.as_ref().map(|f| f.0.metadata()) {
            Some(Ok(m)) => m.len(),
            Some(Err(e)) => {
                tracing::warn!("could not write session summary {}: {e}", path.display());
                return;
            }
            None => return,
        };
        if let Err(e) = write_summary(&path, &self.summary, journal_len) {
            tracing::warn!("could not write session summary {}: {e}", path.display());
        }
    }

    fn write(&mut self, record: &Record<'_>, sync: bool) -> Result<(), StoreError> {
        if self.write_failed {
            return Err(StoreError::io(
                &self.path,
                io::Error::other("an earlier write failed; resume the journal before appending"),
            ));
        }
        let mut buf = Vec::new();
        let mut line = |r: &Record<'_>| -> Result<(), StoreError> {
            serde_json::to_writer(&mut buf, r)
                .map_err(|e| StoreError::io(&self.path, io::Error::from(e)))?;
            buf.push(b'\n');
            Ok(())
        };
        if let Some(h) = &self.header {
            line(&Record::Session(h.clone()))?;
        }
        line(record)?;
        if self.file.is_none() {
            self.file = Some(open_append(&self.path)?);
        }
        let first = self.header.is_some();
        let refresh = first || !matches!(record, Record::Step(_) | Record::Session(_));
        if refresh {
            // Invalidate before writing so a crash between the journal and the atomic rename
            // leaves a cache miss instead of an indefinitely stale summary.
            let meta = meta_path_for_journal(&self.path);
            match fs::symlink_metadata(&meta) {
                Ok(metadata) if metadata.is_file() => remove_if_present(&meta)?,
                Ok(_) => {} // The listing already ignores a non-file sidecar.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::io(&meta, e)),
            }
        }
        let file = &mut self.file.as_mut().expect("opened above").0;
        if let Err(e) = file.write_all(&buf) {
            self.write_failed = true;
            return Err(StoreError::io(&self.path, e));
        }
        self.header = None;
        self.summary.apply(record);
        if sync {
            file.sync_data()
                .map_err(|e| StoreError::io(&self.path, e))?;
        }
        if refresh {
            self.publish_summary();
        }
        Ok(())
    }
}

/// The one writer of a session's events file. The engine owns it, and writes only while it
/// holds the session's journal (whose lock covers this file).
///
/// A new session's file is created once its journal is ([`Self::begin`]): the events before
/// it (the engine starting, the sandbox coming up, the first turn until the model answers
/// or the turn ends) are held until then and written first. So no file exists without the
/// journal and its lock, and the file always starts at the
/// session's first event.
#[derive(Debug)]
pub struct EventWriter {
    path: PathBuf,
    file: Option<File>,
    /// The journal has not started: events are held in `held`, not written.
    holding: bool,
    /// Lines of the events before the journal started, not written yet.
    held: Vec<u8>,
    /// `seq` of the last of them.
    held_last: u64,
    /// `seq` of the last event in the file (0: none).
    written: u64,
}

impl EventWriter {
    /// The writer of a new session's events: nothing is written until [`Self::begin`]. A
    /// file already at `path` (left by a session of the same id that has no journal) is
    /// replaced then.
    #[must_use]
    pub fn create(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            file: None,
            holding: true,
            held: Vec::new(),
            held_last: 0,
            written: 0,
        }
    }

    /// The session's journal exists now (and this process holds its lock): write the
    /// events held so far, and every later one as it comes. Does nothing the second time.
    pub fn begin(&mut self) -> Result<(), StoreError> {
        if !self.holding {
            return Ok(());
        }
        self.holding = false;
        if self.held.is_empty() {
            return Ok(());
        }
        let held = std::mem::take(&mut self.held);
        let last = self.held_last;
        self.write_line(&held, false)?;
        self.written = last;
        Ok(())
    }

    /// Continue the events of a resumed session: the `seq` of the last stored event (0
    /// when none, or no file), and the writer. Call it while holding the session's journal
    /// ([`SessionWriter::resume_locked`]): an incomplete last line (a write cut by a crash)
    /// is cut off. A complete last line that does not parse, or damage before it, is not
    /// cut: the writer is refused (the `seq` returned is then the last one that could be
    /// read, so the numbers still go on after it).
    pub fn resume(path: &Path) -> (u64, Result<Self, StoreError>) {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            // A session stored before its events were: its journal is there already.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut w = Self::create(path);
                w.holding = false;
                return (0, Ok(w));
            }
            Err(e) => return (0, Err(StoreError::io(path, e))),
        };
        let (lines, torn) = complete_lines(&bytes);
        let (mut last, mut valid_len, mut bad) = (0, 0, None);
        for (n, start, line) in lines {
            match serde_json::from_slice::<SeqOnly>(line) {
                Ok(e) if bad.is_none() => {
                    last = e.seq;
                    valid_len = (start + line.len() + 1) as u64;
                }
                Ok(e) => last = last.max(e.seq),
                Err(e) => {
                    bad.get_or_insert((n, e.to_string()));
                }
            }
        }
        if let Some((line, message)) = bad {
            return (
                last,
                Err(StoreError::Corrupt {
                    path: path.to_owned(),
                    line,
                    message,
                }),
            );
        }
        let writer = (|| {
            let file = OpenOptions::new()
                .append(true)
                .open(path)
                .map_err(|e| StoreError::io(path, e))?;
            if torn {
                file.set_len(valid_len)
                    .map_err(|e| StoreError::io(path, e))?;
            }
            Ok(Self {
                path: path.to_owned(),
                file: Some(file),
                holding: false,
                held: Vec::new(),
                held_last: 0,
                written: last,
            })
        })();
        (last, writer)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `seq` of the last event in the file (0: none yet).
    #[must_use]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Append one event, as one `write` of its line (held instead until [`Self::begin`]).
    /// `fdatasync` follows a [`EventKind::TurnFinished`] and [`EventKind::Closed`]. Returns
    /// the length of the line.
    pub fn write(&mut self, ev: &Event) -> Result<usize, StoreError> {
        let mut line =
            serde_json::to_vec(ev).map_err(|e| StoreError::io(&self.path, io::Error::from(e)))?;
        line.push(b'\n');
        let len = line.len();
        if self.holding {
            self.held.extend_from_slice(&line);
            self.held_last = ev.seq;
            return Ok(len);
        }
        let sync = matches!(
            ev.kind,
            EventKind::TurnFinished { .. } | EventKind::Closed { .. }
        );
        self.write_line(&line, sync)?;
        self.written = ev.seq;
        Ok(len)
    }

    /// One `write` of whole lines, opening the file first if it is not yet.
    fn write_line(&mut self, lines: &[u8], sync: bool) -> Result<(), StoreError> {
        if self.file.is_none() {
            self.file = Some(self.open()?);
        }
        let file = self.file.as_mut().expect("opened above");
        file.write_all(lines)
            .and_then(|()| if sync { file.sync_data() } else { Ok(()) })
            .map_err(|e| StoreError::io(&self.path, e))
    }

    fn open(&self) -> Result<File, StoreError> {
        if let Some(dir) = self.path.parent() {
            create_private_dir(dir).map_err(|e| StoreError::io(&self.path, e))?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&self.path)
            .map_err(|e| StoreError::io(&self.path, e))?;
        Ok(file)
    }
}

/// What finding an event by its `seq` reads of a line.
#[derive(Deserialize)]
pub(crate) struct SeqOnly {
    pub(crate) seq: u64,
}

/// The stored events of a session with a `seq` above `after_seq`, in order. An incomplete
/// last line (a crash) is not read, nor is a complete last line that does not parse;
/// anything else that does not parse is an error.
pub fn read_events(path: &Path, after_seq: u64) -> Result<Vec<Event>, StoreError> {
    read_events_between(path, EventsPos::default(), after_seq, u64::MAX, usize::MAX)
        .map(|(evs, _)| evs)
}

/// [`read_events`] of a session by id. A session stored before its events were (a journal
/// without an events file) has none; an events file without a journal is no session.
pub fn read_events_id(dir: &Path, id: &str, after_seq: u64) -> Result<Vec<Event>, StoreError> {
    if !valid_session_id(id) {
        return Err(StoreError::BadId(id.to_owned()));
    }
    if !journal_path(dir, id).is_file() {
        return Err(StoreError::NotFound(id.to_owned()));
    }
    let path = events_path(dir, id);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    read_events(&path, after_seq)
}

/// Where a reader of an events file stands: the byte offset of the next line it has not
/// taken, and how many lines come before it. Taking up a read there skips what it already
/// read, so following a file batch by batch reads each line once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EventsPos {
    pub(crate) offset: u64,
    pub(crate) line: usize,
}

#[cfg(test)]
thread_local! {
    /// Lines [`read_events_between`] read on this thread: tests see what a replay costs.
    pub(crate) static EVENT_LINES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// At most `limit` stored events with `after < seq < before`, in order, read from `from` on,
/// and where the next read takes up. `from` must not be past the line of `after + 1`: a
/// position this returned for an `after` no greater is. Reads line by line: memory holds
/// what is returned, not the file.
pub(crate) fn read_events_between(
    path: &Path,
    from: EventsPos,
    after: u64,
    before: u64,
    limit: usize,
) -> Result<(Vec<Event>, EventsPos), StoreError> {
    use std::io::{BufRead as _, Seek as _};
    let mut file = File::open(path).map_err(|e| StoreError::io(path, e))?;
    if from.offset > 0 {
        file.seek(io::SeekFrom::Start(from.offset))
            .map_err(|e| StoreError::io(path, e))?;
    }
    let mut reader = io::BufReader::new(file);
    let mut out = Vec::new();
    let mut line = Vec::new();
    // A line that did not parse: an error only if a complete line follows it.
    let mut bad: Option<(usize, String)> = None;
    // Past the last line taken (returned or skipped): not past a line that did not parse,
    // nor one at `before` or later.
    let mut pos = from;
    let mut n = from.line;
    while out.len() < limit {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| StoreError::io(path, e))?;
        #[cfg(test)]
        EVENT_BYTES_READ.with(|c| c.set(c.get() + read));
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        #[cfg(test)]
        EVENT_LINES_READ.with(|c| c.set(c.get() + 1));
        n += 1;
        if let Some((line, message)) = bad.take() {
            return Err(StoreError::Corrupt {
                path: path.to_owned(),
                line,
                message,
            });
        }
        let seq = match serde_json::from_slice::<SeqOnly>(&line) {
            Ok(s) => s.seq,
            Err(e) => {
                bad = Some((n, e.to_string()));
                continue;
            }
        };
        if seq >= before {
            break;
        }
        if seq > after {
            match serde_json::from_slice::<Event>(&line) {
                Ok(ev) => out.push(ev),
                Err(e) => {
                    bad = Some((n, e.to_string()));
                    continue;
                }
            }
        }
        pos = EventsPos {
            offset: pos.offset + read as u64,
            line: n,
        };
    }
    Ok((out, pos))
}

/// A journal replayed into the state a resumed session starts from.
#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub path: PathBuf,
    /// The first record, with the provider of the last [`StepRecord::provider`] move.
    pub header: SessionHeader,
    /// What the sandbox was last built from: the header's, or the last `spec` record's.
    pub spec: SessionSpec,
    /// The conversation, exactly as it was last sent to the model plus the last reply.
    pub messages: Vec<Value>,
    /// Turns run so far (the next turn is `turns + 1`). A turn that was cut short by the
    /// death of the process counts.
    pub turns: u64,
    pub totals: UsageTotals,
    /// Model of the last turn (the header's when there is none).
    pub model: String,
    /// Time of the last record.
    pub last_ts: String,
    pub title: Option<String>,
    /// The turn the journal stops in the middle of: its steps are there, its `turn` record
    /// is not (the process died in it). `messages` then ends where that turn got to.
    pub cut_turn: Option<u64>,
    /// The file ended in an incomplete line, which was ignored.
    pub truncated: bool,
    /// Bytes of the file that hold complete records.
    pub valid_len: u64,
    /// Records read.
    pub records: usize,
    /// What follows `valid_len` is a complete line that does not parse, not a line cut by a
    /// crash: reading goes on without it, writing does not ([`SessionWriter::resume_locked`]).
    pub unparsed_tail: bool,
}

/// `(line number, start offset, bytes without the newline)`.
type Line<'a> = (usize, usize, &'a [u8]);

/// The complete lines of `bytes`, and whether bytes without a final newline follow them.
fn complete_lines(bytes: &[u8]) -> (Vec<Line<'_>>, bool) {
    let mut lines = Vec::new();
    let mut start = 0;
    while let Some(nl) = bytes[start..].iter().position(|b| *b == b'\n') {
        lines.push((lines.len() + 1, start, &bytes[start..start + nl]));
        start += nl + 1;
    }
    (lines, start < bytes.len())
}

/// Read and replay a journal. An incomplete last line is tolerated; anything else that
/// does not parse is an error.
pub fn load(path: &Path) -> Result<LoadedSession, StoreError> {
    let bytes = read_journal(path)?;
    replay_journal(path, &bytes)
}

/// [`load`] of journal `bytes` already read from `path`: the replay rules one adapter
/// shares with another (the file's base + suffix records, resets, the last spec and title).
pub(crate) fn replay_journal(path: &Path, bytes: &[u8]) -> Result<LoadedSession, StoreError> {
    let (lines, mut truncated) = complete_lines(bytes);
    let corrupt = |line: usize, message: String| StoreError::Corrupt {
        path: path.to_owned(),
        line,
        message,
    };
    let mut header: Option<SessionHeader> = None;
    let mut spec: Option<SessionSpec> = None;
    let mut messages: Vec<Value> = Vec::new();
    let (mut turns, mut totals, mut model) = (0, UsageTotals::default(), String::new());
    let mut last_ts = String::new();
    let mut title = None;
    let mut cut_turn = None;
    let mut valid_len = 0;
    let (mut records, mut unparsed_tail) = (0, false);
    let count = lines.len();
    for (n, start, line) in lines {
        let record: Record<'static> = match serde_json::from_slice(line) {
            Ok(r) => r,
            // A complete last line that does not parse: not read (a reader loses nothing by
            // going on without it), and never cut off by a writer.
            Err(_) if n == count && n > 1 && !truncated => {
                truncated = true;
                unparsed_tail = true;
                break;
            }
            Err(e) => return Err(corrupt(n, e.to_string())),
        };
        match record {
            Record::Session(h) if n == 1 => {
                if !(OLDEST_FORMAT_VERSION..=FORMAT_VERSION).contains(&h.v) {
                    return Err(corrupt(n, format!("unsupported format version {}", h.v)));
                }
                last_ts.clone_from(&h.ts);
                model.clone_from(&h.model);
                header = Some(h);
            }
            Record::Session(_) => return Err(corrupt(n, "a second session header".into())),
            _ if header.is_none() => {
                return Err(corrupt(n, "the first line is not a session header".into()));
            }
            Record::Step(t) => {
                if t.base > messages.len() {
                    return Err(corrupt(
                        n,
                        bad_base("step of turn", t.turn, t.base, &messages),
                    ));
                }
                messages.truncate(t.base);
                messages.extend(t.messages.into_owned());
                turns = turns.max(t.turn);
                totals = t.totals;
                model = t.model;
                last_ts = t.ts;
                if let (Some(moved), Some(h)) = (t.provider, header.as_mut()) {
                    h.provider = moved.provider;
                    h.base_url = moved.base_url;
                }
                // Step 0 is written between turns (a compaction on request).
                if t.step > 0 {
                    cut_turn = Some(t.turn);
                }
            }
            Record::Turn(t) => {
                if t.base > messages.len() {
                    return Err(corrupt(n, bad_base("turn", t.turn, t.base, &messages)));
                }
                messages.truncate(t.base);
                messages.extend(t.messages.into_owned());
                turns = turns.max(t.turn);
                totals = t.totals;
                model = t.model;
                last_ts = t.ts;
                cut_turn = None;
            }
            Record::Reset { ts } => {
                messages.clear();
                last_ts = ts;
                cut_turn = None;
            }
            Record::Spec { ts, spec: s } => {
                spec = Some(s);
                last_ts = ts;
            }
            Record::Title { ts, title: value } => {
                title = value;
                last_ts = ts;
            }
            Record::End { ts, .. } => last_ts = ts,
        }
        valid_len = (start + line.len() + 1) as u64;
        records = n;
    }
    let Some(header) = header else {
        return Err(corrupt(1, "no session header".into()));
    };
    Ok(LoadedSession {
        path: path.to_owned(),
        spec: spec.unwrap_or_else(|| header.spec.clone()),
        header,
        messages,
        turns,
        totals,
        model,
        last_ts,
        title,
        cut_turn,
        truncated,
        valid_len,
        records,
        unparsed_tail,
    })
}

fn bad_base(what: &str, turn: u64, base: usize, messages: &[Value]) -> String {
    format!(
        "{what} {turn} keeps {base} messages but only {} exist",
        messages.len()
    )
}

/// Load a session by id.
pub fn load_id(dir: &Path, id: &str) -> Result<LoadedSession, StoreError> {
    if !valid_session_id(id) {
        return Err(StoreError::BadId(id.to_owned()));
    }
    let path = journal_path(dir, id);
    if !path.is_file() {
        return Err(StoreError::NotFound(id.to_owned()));
    }
    load(&path)
}

/// A stored session, for listings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub created: String,
    /// Time of the journal's last complete record (a step of a turn that was cut counts).
    pub last_active: String,
    pub turns: u64,
    pub model: String,
    /// The current spec (see [`LoadedSession::spec`]).
    pub spec: SessionSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl SessionSummary {
    fn from_header(header: &SessionHeader) -> Self {
        Self {
            id: header.id.clone(),
            created: header.ts.clone(),
            last_active: header.ts.clone(),
            turns: 0,
            model: header.model.clone(),
            spec: header.spec.clone(),
            title: None,
        }
    }

    fn from_loaded(loaded: &LoadedSession) -> Self {
        Self {
            last_active: loaded.last_ts.clone(),
            turns: loaded.turns,
            model: loaded.model.clone(),
            spec: loaded.spec.clone(),
            title: loaded.title.clone(),
            ..Self::from_header(&loaded.header)
        }
    }

    fn apply(&mut self, record: &Record<'_>) {
        let ts = match record {
            Record::Step(step) => {
                self.turns = self.turns.max(step.turn);
                self.model.clone_from(&step.model);
                &step.ts
            }
            Record::Turn(turn) => {
                self.turns = self.turns.max(turn.turn);
                self.model.clone_from(&turn.model);
                &turn.ts
            }
            Record::Spec { ts, spec } => {
                self.spec.clone_from(spec);
                ts
            }
            Record::Title { ts, title } => {
                self.title.clone_from(title);
                ts
            }
            Record::Reset { ts } | Record::End { ts, .. } => ts,
            Record::Session(_) => return,
        };
        self.last_active.clone_from(ts);
    }
}

/// What `<id>.meta.json` holds: the summary, and the length of the journal it describes.
/// A journal of another length has records the summary has not seen (steps of a turn
/// that was killed, or records of an older crab), so it is not used then.
#[derive(Serialize, Deserialize)]
struct MetaFile<S> {
    journal_len: u64,
    summary: S,
}

fn write_summary(path: &Path, summary: &SessionSummary, journal_len: u64) -> io::Result<()> {
    let bytes = serde_json::to_vec(&MetaFile {
        journal_len,
        summary,
    })?;
    if bytes.len() as u64 > MAX_META_BYTES {
        // The journal still supports specs that are too large to cache.
        return Err(io::Error::other("summary exceeds the metadata size limit"));
    }
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let result = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The summary in `path`, if it is of session `id` and was written for a journal of
/// `journal_len` bytes.
fn read_summary(path: &Path, id: &str, journal_len: u64) -> Option<SessionSummary> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_META_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_META_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    #[cfg(test)]
    META_BYTES_READ.with(|c| c.set(c.get() + bytes.len()));
    if bytes.len() as u64 > MAX_META_BYTES {
        return None;
    }
    let meta: MetaFile<SessionSummary> = serde_json::from_slice(&bytes).ok()?;
    (meta.summary.id == id && meta.journal_len == journal_len).then_some(meta.summary)
}

#[cfg(test)]
thread_local! {
    static META_BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static JOURNAL_BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EVENT_BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What a listing reads of a record: the message payload is skipped, not parsed.
#[derive(Deserialize)]
struct Slim {
    #[serde(rename = "type")]
    kind: String,
    ts: String,
    #[serde(default)]
    turn: u64,
    model: Option<String>,
    title: Option<String>,
}

/// Summarise one journal without replaying its messages.
pub fn summarize(path: &Path) -> Result<SessionSummary, StoreError> {
    let bytes = read_journal(path)?;
    summarize_journal(path, &bytes)
}

/// [`summarize`] of journal `bytes` already read from `path`.
pub(crate) fn summarize_journal(path: &Path, bytes: &[u8]) -> Result<SessionSummary, StoreError> {
    let (lines, _) = complete_lines(bytes);
    let corrupt = |line: usize, message: String| StoreError::Corrupt {
        path: path.to_owned(),
        line,
        message,
    };
    let mut lines = lines.into_iter();
    let header = match lines.next().map(|(_, _, l)| serde_json::from_slice(l)) {
        Some(Ok(Record::Session(h))) => h,
        Some(Err(e)) => return Err(corrupt(1, e.to_string())),
        _ => return Err(corrupt(1, "no session header".into())),
    };
    let mut summary = SessionSummary::from_header(&header);
    for (_, _, line) in lines {
        // A broken line ends the listing of this file; `load` says what is wrong with it.
        let Ok(r) = serde_json::from_slice::<Slim>(line) else {
            break;
        };
        match r.kind.as_str() {
            "turn" | "step" => {
                summary.turns = summary.turns.max(r.turn);
                if let Some(model) = r.model {
                    summary.model = model;
                }
            }
            "title" => summary.title = r.title,
            "spec" => {
                if let Ok(Record::Spec { spec: s, .. }) = serde_json::from_slice(line) {
                    summary.spec = s;
                }
            }
            _ => {}
        }
        summary.last_active = r.ts;
    }
    Ok(summary)
}

fn read_journal(path: &Path) -> Result<Vec<u8>, StoreError> {
    let bytes = fs::read(path).map_err(|e| StoreError::io(path, e))?;
    #[cfg(test)]
    JOURNAL_BYTES_READ.with(|c| c.set(c.get() + bytes.len()));
    Ok(bytes)
}

/// Read a session summary by id, falling back to its journal when the summary is missing,
/// unreadable, or written for a journal of another length (the journal is only `stat`ed).
pub fn summarize_id(dir: &Path, id: &str) -> Result<SessionSummary, StoreError> {
    let (path, journal_len) = existing_journal(dir, id)?;
    let summary =
        read_summary(&meta_path(dir, id), id, journal_len).map_or_else(|| summarize(&path), Ok);
    summary.map_err(|e| missing_id(e, id))
}

/// The journal of `id` and its length.
fn existing_journal(dir: &Path, id: &str) -> Result<(PathBuf, u64), StoreError> {
    if !valid_session_id(id) {
        return Err(StoreError::BadId(id.to_owned()));
    }
    let path = journal_path(dir, id);
    match fs::metadata(&path) {
        Ok(m) if m.is_file() => Ok((path, m.len())),
        Ok(_) => Err(StoreError::NotFound(id.to_owned())),
        Err(e) => Err(missing_id(StoreError::io(&path, e), id)),
    }
}

fn missing_id(error: StoreError, id: &str) -> StoreError {
    match error {
        StoreError::Io { ref source, .. } if source.kind() == io::ErrorKind::NotFound => {
            StoreError::NotFound(id.to_owned())
        }
        error => error,
    }
}

fn lock_existing(path: &Path, strict: bool) -> Result<FileLock, StoreError> {
    let file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| StoreError::io(path, e))?;
    let lock = match file.try_lock() {
        Ok(()) => FileLock(file),
        Err(fs::TryLockError::WouldBlock) => {
            return Err(StoreError::Locked {
                path: path.to_owned(),
            });
        }
        // Preserve resume on filesystems without locks. Deletion requires the lock.
        Err(fs::TryLockError::Error(e)) if strict => return Err(StoreError::io(path, e)),
        Err(fs::TryLockError::Error(_)) => FileLock(file),
    };
    let current = fs::metadata(path).map_err(|e| StoreError::io(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = lock.0.metadata().map_err(|e| StoreError::io(path, e))?;
        if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
            return Err(StoreError::Changed {
                path: path.to_owned(),
            });
        }
    }
    if !current.is_file() {
        return Err(StoreError::Changed {
            path: path.to_owned(),
        });
    }
    Ok(lock)
}

fn remove_if_present(path: &Path) -> Result<(), StoreError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::io(path, e)),
    }
}

/// Set or clear the title of a stored, inactive session.
pub fn set_title(dir: &Path, id: &str, title: Option<&str>) -> Result<SessionSummary, StoreError> {
    let (path, _) = existing_journal(dir, id)?;
    let title = title.map(normalize_title).transpose()?;
    let (_, mut writer) = SessionWriter::resume_locked(&path).map_err(|e| missing_id(e, id))?;
    writer.write_title(title)
}

/// Delete an inactive session and its sidecars while holding its journal lock.
pub fn delete(dir: &Path, id: &str) -> Result<(), StoreError> {
    let (path, _) = existing_journal(dir, id)?;
    let _lock = lock_existing(&path, true).map_err(|e| missing_id(e, id))?;
    // Keep the journal in place until cleanup succeeds. This allows retrying an I/O
    // failure and prevents a new journal with this id from acquiring old sidecars.
    remove_if_present(&events_path(dir, id))?;
    remove_if_present(&meta_path(dir, id))?;
    fs::remove_file(&path).map_err(|e| missing_id(StoreError::io(&path, e), id))
}

/// Every stored session, most recently active first. Files that cannot be read are skipped.
pub fn list(dir: &Path) -> Result<Vec<SessionSummary>, StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::io(dir, e)),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|x| x != "jsonl") || !valid_session_id(id) {
            continue;
        }
        match summarize_id(dir, id) {
            Ok(s) => out.push(s),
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn header(id: &str) -> SessionHeader {
        SessionHeader::new(
            id,
            "fake-model",
            "sys",
            SessionSpec {
                dir: "/home/dev/app".into(),
                template: "base".into(),
                backend: "docker".into(),
                mounts: vec![MountSpec {
                    source: MountSource::Host {
                        host: "/home/dev/app".into(),
                    },
                    guest: "/work/app".into(),
                    read_only: false,
                }],
                ..SessionSpec::default()
            },
        )
    }

    fn turn(n: u64, base: usize, messages: Vec<Value>) -> Record<'static> {
        let mut totals = UsageTotals::default();
        for _ in 0..n {
            totals.add("fake-model", &Usage::default());
        }
        Record::Turn(TurnRecord {
            ts: now_ts(),
            started: now_ts(),
            turn: n,
            model: "fake-model".into(),
            base,
            messages: Cow::Owned(messages),
            outcome: TurnOutcome::Done,
            in_flight: None,
            usage: Usage::default(),
            totals,
            timings: TurnTimings::default(),
        })
    }

    fn user(t: &str) -> Value {
        json!({"role": "user", "content": t})
    }

    #[test]
    fn records_have_a_stable_wire_shape() {
        let h = serde_json::to_value(Record::Session(header("s1"))).unwrap();
        assert_eq!(h["type"], "session");
        assert_eq!(h["v"], 2);
        assert_eq!(
            h["spec"]["mounts"][0],
            json!({"kind": "host", "host": "/home/dev/app", "guest": "/work/app", "read_only": false})
        );
        assert!(h["ts"].as_str().unwrap().ends_with('Z'));
        let t = serde_json::to_value(turn(1, 0, vec![user("hi")])).unwrap();
        assert_eq!(t["type"], "turn");
        assert_eq!(t["outcome"], json!({"type": "done"}));
        assert_eq!(t["messages"], json!([{"role": "user", "content": "hi"}]));
        assert!(t.get("in_flight").is_none());
        let failed = serde_json::to_value(TurnOutcome::Failed("boom".into())).unwrap();
        assert_eq!(failed, json!({"type": "failed", "message": "boom"}));
        let flight = serde_json::to_value(InFlight::Tools {
            step: 2,
            running: vec![("t1".into(), "bash".into())],
            unconfirmed: Vec::new(),
        })
        .unwrap();
        assert_eq!(
            flight,
            json!({"during": "tools", "step": 2, "running": [["t1", "bash"]]})
        );
    }

    #[test]
    fn the_file_appears_with_the_first_record_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = sessions_dir(dir.path());
        let path = journal_path(&sessions, "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        assert!(!w.started() && !path.exists());
        w.append(&turn(1, 0, vec![user("a")])).unwrap();
        assert!(w.started());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&sessions), 0o700);
        }
        // One writer: a second one on the same journal is refused while the first lives.
        let e = SessionWriter::resume(&path, 0).unwrap_err();
        assert!(matches!(e, StoreError::Locked { .. }), "{e}");
        drop(w);
        let s = load(&path).unwrap();
        assert_eq!(s.messages, [user("a")]);
        SessionWriter::resume(&path, s.valid_len).unwrap();
    }

    #[test]
    fn replay_applies_bases_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        w.append(&turn(1, 0, vec![user("a"), user("b")])).unwrap();
        // A turn that rewrote message 1 and added one.
        w.append(&turn(2, 1, vec![user("B"), user("c")])).unwrap();
        // A rolled-back turn: nothing changes but the counter.
        w.append(&turn(3, 3, vec![])).unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.messages, [user("a"), user("B"), user("c")]);
        assert_eq!((s.turns, s.totals.requests), (3, 3));
        assert!(!s.truncated);
        assert_eq!(s.valid_len, fs::metadata(&path).unwrap().len());

        w.append(&Record::Reset { ts: now_ts() }).unwrap();
        w.append(&turn(4, 0, vec![user("d")])).unwrap();
        w.append(&Record::End {
            ts: now_ts(),
            turns: 4,
            totals: UsageTotals::default(),
        })
        .unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.messages, [user("d")]);
        assert_eq!(s.turns, 4);
        assert_eq!(s.spec, s.header.spec);

        // A resume with other mounts: the last spec is the session's, the header stays.
        let moved = SessionSpec {
            dir: "/home/dev/moved".into(),
            ..s.header.spec.clone()
        };
        w.append(&Record::Spec {
            ts: now_ts(),
            spec: moved.clone(),
        })
        .unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.spec, moved);
        assert_ne!(s.header.spec, moved);
        assert_eq!(summarize(&path).unwrap().spec, moved);
        assert_eq!(summarize(&path).unwrap().turns, 4);

        // A base past the end is corruption, not something to guess around.
        w.append(&turn(5, 9, vec![])).unwrap();
        let e = load(&path).unwrap_err().to_string();
        assert!(
            e.contains("line 9") && e.contains("keeps 9 messages"),
            "{e}"
        );
    }

    #[test]
    fn an_incomplete_last_line_is_dropped_and_cut_off_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        w.append(&turn(1, 0, vec![user("a")])).unwrap();
        let good = fs::metadata(&path).unwrap().len();
        w.append(&turn(2, 1, vec![user("b")])).unwrap();
        drop(w);
        let whole = fs::read(&path).unwrap();

        // Every cut inside the last record loads as the state before it.
        for cut in [good + 1, good + 40, whole.len() as u64 - 1] {
            fs::write(&path, &whole[..cut as usize]).unwrap();
            let s = load(&path).unwrap();
            assert!(s.truncated, "cut at {cut}");
            assert_eq!(s.valid_len, good);
            assert_eq!(s.messages, [user("a")]);
            assert_eq!(s.turns, 1);
        }
        // A complete last line that does not parse (a record of a newer version, damage) is
        // not read either. It is not a torn write, though: a writer does not cut it off.
        let mut torn = whole[..good as usize].to_vec();
        torn.extend(b"{\"type\":\"turn\",\"ts\":\n");
        fs::write(&path, &torn).unwrap();
        let s = load(&path).unwrap();
        assert!(s.truncated && s.unparsed_tail);
        assert_eq!((s.valid_len, s.records), (good, 2));
        let e = SessionWriter::resume(&path, s.valid_len).unwrap_err();
        assert!(matches!(e, StoreError::Corrupt { line: 3, .. }), "{e}");
        assert_eq!(fs::read(&path).unwrap(), torn, "nothing was cut");

        // Resuming cuts an incomplete tail off, so the next record starts on its own line.
        fs::write(&path, &whole[..good as usize + 40]).unwrap();
        let s = load(&path).unwrap();
        assert!(s.truncated && !s.unparsed_tail);
        let mut w = SessionWriter::resume(&path, s.valid_len).unwrap();
        w.append(&turn(2, 1, vec![user("c")])).unwrap();
        let s = load(&path).unwrap();
        assert!(!s.truncated);
        assert_eq!(s.messages, [user("a"), user("c")]);

        // A broken line in the middle is not tolerated.
        let mut bad = whole[..good as usize].to_vec();
        bad.extend(b"not json\n");
        bad.extend(&whole[good as usize..]);
        fs::write(&path, &bad).unwrap();
        let e = load(&path).unwrap_err();
        assert!(matches!(e, StoreError::Corrupt { line: 3, .. }), "{e}");
        // Nor is a file without a header.
        fs::write(&path, b"{\"type\":\"sess").unwrap();
        assert!(load(&path).is_err());
    }

    fn step(turn: u64, n: u32, base: usize, messages: Vec<Value>) -> Record<'static> {
        let mut totals = UsageTotals::default();
        for _ in 0..n {
            totals.add("fake-model", &Usage::default());
        }
        Record::Step(StepRecord {
            ts: now_ts(),
            turn,
            step: n,
            model: "fake-model".into(),
            base,
            messages: Cow::Owned(messages),
            totals,
            compaction: None,
            provider: None,
        })
    }

    /// M2: what a turn did is in the journal step by step, so a process that dies in the
    /// middle of a turn loses none of the steps that finished.
    #[test]
    fn steps_are_replayed_and_a_journal_cut_mid_turn_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        // The file appears with the first step, not with the first finished turn.
        w.append_unsynced(&step(1, 1, 0, vec![user("a"), user("b")]))
            .unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.messages, [user("a"), user("b")]);
        assert_eq!((s.turns, s.cut_turn, s.totals.requests), (1, Some(1), 1));
        assert_eq!(summarize(&path).unwrap().turns, 1);
        // A step that rewrote message 1, then the end of the turn (nothing left to write).
        w.append_unsynced(&step(1, 2, 1, vec![user("B"), user("c")]))
            .unwrap();
        w.sync_file().expect("a file to flush").sync_data().unwrap();
        assert_eq!(
            load(&path).unwrap().messages,
            [user("a"), user("B"), user("c")]
        );
        w.append(&turn(1, 3, vec![])).unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.messages, [user("a"), user("B"), user("c")]);
        assert_eq!((s.turns, s.cut_turn), (1, None));
        // The next turn is cut after its first step: the steps stay, the turn counts.
        w.append_unsynced(&step(2, 1, 3, vec![user("d")])).unwrap();
        drop(w);
        let s = load(&path).unwrap();
        assert_eq!(s.messages.len(), 4);
        assert_eq!((s.turns, s.cut_turn), (2, Some(2)));
        // A step whose base is past the end is corruption.
        let mut w = SessionWriter::resume(&path, s.valid_len).unwrap();
        w.append(&step(2, 2, 9, vec![])).unwrap();
        let e = load(&path).unwrap_err().to_string();
        assert!(e.contains("step of turn 2 keeps 9 messages"), "{e}");
    }

    /// A journal of format version 1 (no `step` records) still loads.
    #[test]
    fn a_version_1_journal_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "old");
        let mut h = header("old");
        h.v = 1;
        let mut w = SessionWriter::create(&path, h);
        w.append(&turn(1, 0, vec![user("a")])).unwrap();
        drop(w);
        let s = load(&path).unwrap();
        assert_eq!((s.header.v, s.turns, s.cut_turn), (1, 1, None));
        let mut h = header("new");
        h.v = FORMAT_VERSION + 1;
        let newer = journal_path(dir.path(), "new");
        SessionWriter::create(&newer, h)
            .append(&turn(1, 0, vec![]))
            .unwrap();
        let e = load(&newer).unwrap_err().to_string();
        assert!(e.contains("unsupported format version 3"), "{e}");
    }

    /// A process spawned while a journal is open (the agent runs commands) gets a copy of
    /// its descriptor (`fork` copies it; `O_CLOEXEC` only closes it at `exec`), and a `flock`
    /// belongs to the shared open file description. `try_clone` makes the same copy
    /// deterministically: dropping the writer must still free the journal, for a new
    /// session's writer and for a resumed one.
    #[test]
    fn dropping_the_writer_unlocks_even_while_a_spawned_child_holds_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        w.append(&turn(1, 0, vec![user("a")])).unwrap();
        let inherited = w.file.as_ref().unwrap().0.try_clone().unwrap();
        drop(w);
        let (_, w) = SessionWriter::resume_locked(&path)
            .unwrap_or_else(|e| panic!("journal still locked after its writer dropped: {e}"));
        let inherited_too = w.file.as_ref().unwrap().0.try_clone().unwrap();
        drop(w);
        SessionWriter::resume_locked(&path)
            .unwrap_or_else(|e| panic!("journal still locked after a resumed writer dropped: {e}"));
        drop((inherited, inherited_too));
    }

    /// Background flushes are kept apart and never outlive `stop`: after it the journal's
    /// lock is the writer's alone, so the next process (or session) can take it.
    #[tokio::test]
    async fn background_sync_flushes_and_releases_the_file_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        assert!(w.sync_file().is_none(), "no file before the first record");
        let mut sync = BackgroundSync::start();
        let started = std::time::Instant::now();
        for n in 1..=50 {
            w.append_unsynced(&step(1, n, 0, vec![user("a")])).unwrap();
            sync.request(w.sync_file().unwrap());
        }
        // Fifty requests did not wait for fifty flushes.
        assert!(started.elapsed() < SYNC_INTERVAL, "{:?}", started.elapsed());
        sync.stop().await;
        drop(w);
        // Nothing holds the lock any more.
        let s = load(&path).unwrap();
        assert_eq!(s.totals.requests, 50);
        SessionWriter::resume(&path, s.valid_len).unwrap();
        // Stopping twice, and requesting after a stop, are harmless.
        sync.stop().await;
    }

    #[test]
    fn a_failed_title_write_requires_resuming_before_another_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let mut writer = SessionWriter::create(&path, header("s1"));
        writer.append(&turn(1, 0, vec![user("one")])).unwrap();

        // Make the next write fail, then give the same writer a usable fd. It must
        // still refuse to append, since a failed write can leave an incomplete line.
        writer.file = Some(FileLock(File::open(&path).unwrap()));
        assert!(writer.set_title(Some("failed")).is_err());
        writer.file = Some(lock_existing(&path, true).unwrap());
        assert!(writer.append(&turn(2, 0, vec![user("two")])).is_err());
        drop(writer);

        let (loaded, mut writer) = SessionWriter::resume_locked(&path).unwrap();
        assert_eq!(loaded.turns, 1);
        assert_eq!(loaded.title, None);
        writer.set_title(Some("Recovered")).unwrap();
        assert_eq!(load(&path).unwrap().title.as_deref(), Some("Recovered"));
    }

    #[test]
    fn first_step_creates_private_summary_and_later_steps_leave_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_path(dir.path(), "s1");
        let meta = path.with_extension("meta.json");
        let mut writer = SessionWriter::create(&path, header("s1"));
        writer
            .append_unsynced(&step(1, 1, 0, vec![user("first")]))
            .unwrap();
        let first = fs::read(&meta).expect("first step creates its summary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&meta).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        writer
            .append_unsynced(&step(2, 1, 0, vec![user("second")]))
            .unwrap();
        assert_eq!(fs::read(&meta).unwrap(), first);
        writer.append(&turn(2, 0, vec![user("done")])).unwrap();
        assert_eq!(list(dir.path()).unwrap()[0].turns, 2);
    }

    /// A summary written before the journal grew (steps of a killed turn, records of an
    /// older crab) is not listed; resuming the session writes a current one.
    #[test]
    fn a_summary_older_than_its_journal_falls_back_and_resume_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let id = "s1";
        let path = journal_path(dir.path(), id);
        let mut writer = SessionWriter::create(&path, header(id));
        writer.append(&turn(1, 0, vec![user("one")])).unwrap();
        let before = list(dir.path()).unwrap().remove(0);
        assert_eq!(before.turns, 1);
        std::thread::sleep(Duration::from_millis(5));
        let cut = step(2, 1, 0, vec![user("two")]);
        let Record::Step(s) = &cut else {
            unreachable!()
        };
        let step_ts = s.ts.clone();
        writer.append_unsynced(&cut).unwrap();
        // Killed in the middle of turn 2: no `turn` record follows the step.
        drop(writer);
        let listed = list(dir.path()).unwrap().remove(0);
        assert_eq!(listed.turns, 2);
        assert_eq!(listed.last_active, step_ts);
        assert_ne!(listed.last_active, before.last_active);

        // An older crab appends without touching the summary.
        std::thread::sleep(Duration::from_millis(5));
        let old_ts = now_ts();
        let mut line = serde_json::to_vec(&Record::Reset { ts: old_ts.clone() }).unwrap();
        line.push(b'\n');
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&line)
            .unwrap();
        assert_eq!(summarize_id(dir.path(), id).unwrap().last_active, old_ts);

        // Resuming rewrites the summary: listing then reads no journal bytes.
        let (_, writer) = SessionWriter::resume_locked(&path).unwrap();
        drop(writer);
        let expected = summarize(&path).unwrap();
        assert_eq!(
            (expected.turns, expected.last_active.as_str()),
            (2, &*old_ts)
        );
        JOURNAL_BYTES_READ.set(0);
        assert_eq!(summarize_id(dir.path(), id).unwrap(), expected);
        assert_eq!(JOURNAL_BYTES_READ.get(), 0);
    }

    #[test]
    fn listing_large_journals_reads_only_their_small_summaries() {
        let dir = tempfile::tempdir().unwrap();
        let message = user(&"x".repeat(64 * 1024));
        for n in 0..1000 {
            let id = format!("session-{n}");
            let path = journal_path(dir.path(), &id);
            let mut writer = SessionWriter::create(&path, header(&id));
            writer.append(&turn(1, 0, vec![message.clone()])).unwrap();
            assert!(fs::metadata(&path).unwrap().len() >= 64 * 1024);
            assert!(fs::metadata(meta_path(dir.path(), &id)).unwrap().len() < 2048);
            fs::write(events_path(dir.path(), &id), b"event").unwrap();
        }

        META_BYTES_READ.set(0);
        JOURNAL_BYTES_READ.set(0);
        EVENT_BYTES_READ.set(0);
        let sessions = list(dir.path()).unwrap();
        assert_eq!(sessions.len(), 1000);
        assert!(sessions.iter().all(|s| s.turns == 1));
        assert!((1..2_048_000).contains(&META_BYTES_READ.get()));
        assert_eq!(JOURNAL_BYTES_READ.get(), 0);
        assert_eq!(EVENT_BYTES_READ.get(), 0);
    }

    #[test]
    fn legacy_and_corrupt_summaries_fall_back_to_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        for (id, version) in [("v1", 1), ("v2", 2)] {
            let path = journal_path(dir.path(), id);
            let mut h = header(id);
            h.v = version;
            let mut writer = SessionWriter::create(&path, h);
            writer.append(&turn(1, 0, vec![user("legacy")])).unwrap();
            drop(writer);
            let meta = meta_path(dir.path(), id);
            fs::remove_file(&meta).unwrap();
            assert_eq!(load_id(dir.path(), id).unwrap().title, None);
            assert!(
                list(dir.path())
                    .unwrap()
                    .iter()
                    .any(|s| s.id == id && s.title.is_none())
            );
            let (_, writer) = SessionWriter::resume_locked(&path).unwrap();
            assert!(meta.is_file());
            drop(writer);

            let expected = set_title(dir.path(), id, Some("From journal")).unwrap();
            fs::write(&meta, b"broken").unwrap();
            assert_eq!(summarize_id(dir.path(), id).unwrap(), expected);
            let file = File::create(&meta).unwrap();
            file.set_len(MAX_META_BYTES + 1).unwrap();
            META_BYTES_READ.set(0);
            assert_eq!(summarize_id(dir.path(), id).unwrap(), expected);
            assert_eq!(META_BYTES_READ.get(), 0);
        }
    }

    #[test]
    fn title_and_delete_validate_ids_and_respect_the_journal_lock() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let id = "s1";
        let path = journal_path(dir, id);
        let events = events_path(dir, id);
        let meta = meta_path(dir, id);
        let mut writer = SessionWriter::create(&path, header(id));
        writer.append(&turn(1, 0, vec![user("first")])).unwrap();
        fs::write(&events, b"event").unwrap();
        let before = [&path, &events, &meta].map(|p| fs::read(p).unwrap());
        assert!(matches!(
            set_title(dir, id, Some("locked")),
            Err(StoreError::Locked { .. })
        ));
        assert!(matches!(delete(dir, id), Err(StoreError::Locked { .. })));
        assert_eq!(
            [&path, &events, &meta].map(|p| fs::read(p).unwrap()),
            before
        );
        drop(writer);

        for title in [
            "",
            "  ",
            "a\nb",
            "a\n",
            "a\tb",
            "a\u{2028}b",
            &"🐚".repeat(201),
        ] {
            assert!(matches!(
                set_title(dir, id, Some(title)),
                Err(StoreError::BadTitle(_))
            ));
        }
        assert_eq!(fs::read(&path).unwrap(), before[0]);
        assert_eq!(
            normalize_title(&"🐚".repeat(200)).unwrap().chars().count(),
            200
        );
        let titled = set_title(dir, id, Some("  A title  ")).unwrap();
        assert_eq!(titled.title.as_deref(), Some("A title"));
        assert_eq!(load_id(dir, id).unwrap().title, titled.title);
        assert_eq!(summarize_id(dir, id).unwrap(), titled);
        let cleared = set_title(dir, id, None).unwrap();
        assert_eq!(cleared.title, None);
        assert_eq!(load_id(dir, id).unwrap().title, None);
        assert_eq!(summarize_id(dir, id).unwrap(), cleared);

        delete(dir, id).unwrap();
        assert!([path, events, meta].iter().all(|p| !p.exists()));
        assert!(matches!(delete(dir, id), Err(StoreError::NotFound(_))));
        assert!(matches!(
            set_title(dir, id, None),
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(delete(dir, "../s1"), Err(StoreError::BadId(_))));
        assert!(matches!(
            set_title(dir, "../s1", None),
            Err(StoreError::BadId(_))
        ));
        fs::write(events_path(dir, id), b"orphan").unwrap();
        write_summary(&meta_path(dir, id), &cleared, 0).unwrap();
        assert!(list(dir).unwrap().is_empty());
    }

    #[test]
    fn listing_is_newest_first_and_ids_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        assert!(list(&dir.path().join("none")).unwrap().is_empty());
        for (id, turns) in [("old", 1), ("new", 3)] {
            let mut w = SessionWriter::create(&journal_path(dir.path(), id), header(id));
            for n in 1..=turns {
                w.append(&turn(n, 0, vec![user("x")])).unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fs::write(dir.path().join("junk.jsonl"), "nope\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let l = list(dir.path()).unwrap();
        let ids: Vec<(&str, u64)> = l.iter().map(|s| (s.id.as_str(), s.turns)).collect();
        assert_eq!(ids, [("new", 3), ("old", 1)]);
        assert_eq!(l[0].spec.dir, PathBuf::from("/home/dev/app"));

        assert_eq!(load_id(dir.path(), "new").unwrap().turns, 3);
        assert!(matches!(
            load_id(dir.path(), "gone"),
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            load_id(dir.path(), "../new"),
            Err(StoreError::BadId(_))
        ));
        assert!(valid_session_id(&new_session_id()));
    }

    #[test]
    fn mount_sets_compare_without_order() {
        let host = |h: &str, g: &str, ro| MountSpec {
            source: MountSource::Host { host: h.into() },
            guest: g.into(),
            read_only: ro,
        };
        let a = [host("/a", "/work/a", false), host("/b", "/work/b", true)];
        let b = [host("/b", "/work/b", true), host("/a", "/work/a", false)];
        assert!(same_mounts(&a, &b));
        assert!(!same_mounts(&a, &b[..1]));
        let rw = [host("/b", "/work/b", false), host("/a", "/work/a", false)];
        assert!(!same_mounts(&a, &rw), "a mode change is a different set");
        assert_eq!(a[1].to_string(), "/b at /work/b (ro)");
    }
}
