//! The session store: one append-only JSONL journal per session, holding the exact API
//! messages (thinking blocks with their signatures, images with their bytes), so a session
//! can be resumed in a new sandbox.
//!
//! `<state root>/agent/sessions/<session id>.jsonl`, directory `0700`, files `0600`. One
//! [`Record`] per line:
//!
//! - `session`: the header, always the first line: id, model, system prompt and the
//!   [`SessionSpec`] (template, backend, mounts, ...) a resume needs to rebuild the sandbox.
//! - `turn`: written once per user turn, when it ends. It carries the change the turn made
//!   to the history as `base` + `messages`: keep the first `base` messages, replace
//!   everything after them with `messages`. A plain turn has `base` = the previous length;
//!   a turn that rewrote earlier messages (image elision, a rejected image, a rollback) has
//!   a smaller `base`. Also the outcome, the usage, the running totals and the timing marks.
//! - `reset`: the conversation was forgotten.
//! - `spec`: the session was resumed with another [`SessionSpec`] (other mounts, another
//!   template); the last one is the session's.
//! - `end`: the session was closed (a resumed session has one per run).
//!
//! A record counts once its newline is on disk. A crash can only leave an incomplete last
//! line, which [`load`] drops; the turn that was running is lost, nothing before it is.
//!
//! This module names no backend and no terminal: the engine writes through
//! [`SessionWriter`], front ends read with [`load`] and [`list`].

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cost::UsageTotals;
use crate::engine::{InFlight, TurnOutcome, TurnTimings};
use crate::llm::Usage;

/// Journal format version, in the header.
pub const FORMAT_VERSION: u32 = 1;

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
    /// The provider the session runs on (`anthropic`, `opencode`, ...). Empty in journals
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

/// One line of a journal. Every record carries a wall-clock `ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record<'a> {
    Session(SessionHeader),
    Turn(TurnRecord<'a>),
    Reset {
        ts: String,
    },
    Spec {
        ts: String,
        spec: SessionSpec,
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
    #[error("session journal {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("session journal {}: line {line}: {message}", path.display())]
    Corrupt {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("session journal {} is in use by another crabagent", path.display())]
    Locked { path: PathBuf },
    #[error(
        "session journal {} was written by another crabagent while it was being resumed; try again",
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

fn open_append(path: &Path) -> Result<File, StoreError> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir).map_err(|e| StoreError::io(path, e))?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|e| StoreError::io(path, e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(StoreError::Locked {
            path: path.to_owned(),
        }),
        // A file system without locks: one writer is then the user's business.
        Err(fs::TryLockError::Error(_)) => Ok(file),
    }
}

/// The one writer of a journal. The engine owns it.
///
/// A new session's file is created with its first record, so a session that never finished
/// a turn leaves nothing behind.
#[derive(Debug)]
pub struct SessionWriter {
    path: PathBuf,
    file: Option<File>,
    /// Written before the first record of a new session.
    header: Option<SessionHeader>,
}

impl SessionWriter {
    /// The writer of a new session. Nothing is written yet.
    #[must_use]
    pub fn create(path: &Path, header: SessionHeader) -> Self {
        Self {
            path: path.to_owned(),
            file: None,
            header: Some(header),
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
    /// other `crabagent` can write it. Only an incomplete last line (a write cut by a crash)
    /// is removed. A complete last line that does not parse is not a torn write (a record is
    /// one write that ends with its newline): it is a record of a newer version, or damage,
    /// and the session is refused rather than cut.
    pub fn resume_locked(path: &Path) -> Result<(LoadedSession, Self), StoreError> {
        let mut opts = OpenOptions::new();
        opts.append(true);
        let file = opts.open(path).map_err(|e| StoreError::io(path, e))?;
        match file.try_lock() {
            Ok(()) | Err(fs::TryLockError::Error(_)) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(StoreError::Locked {
                    path: path.to_owned(),
                });
            }
        }
        let loaded = load(path)?;
        let len = file.metadata().map_err(|e| StoreError::io(path, e))?.len();
        if len > loaded.valid_len {
            if loaded.unparsed_tail {
                return Err(StoreError::Corrupt {
                    path: path.to_owned(),
                    line: loaded.records + 1,
                    message: "the last record is complete but not understood (written by a \
                              newer crabagent, or damaged); the session is not continued, so \
                              that nothing is cut off"
                        .into(),
                });
            }
            file.set_len(loaded.valid_len)
                .map_err(|e| StoreError::io(path, e))?;
        }
        Ok((
            loaded,
            Self {
                path: path.to_owned(),
                file: Some(file),
                header: None,
            },
        ))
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
        let file = self.file.as_mut().expect("opened above");
        file.write_all(&buf)
            .and_then(|()| file.sync_data())
            .map_err(|e| StoreError::io(&self.path, e))?;
        self.header = None;
        Ok(())
    }
}

/// A journal replayed into the state a resumed session starts from.
#[derive(Debug, Clone)]
pub struct LoadedSession {
    pub path: PathBuf,
    pub header: SessionHeader,
    /// What the sandbox was last built from: the header's, or the last `spec` record's.
    pub spec: SessionSpec,
    /// The conversation, exactly as it was last sent to the model plus the last reply.
    pub messages: Vec<Value>,
    /// Turns run so far (the next turn is `turns + 1`).
    pub turns: u64,
    pub totals: UsageTotals,
    /// Model of the last turn (the header's when there is none).
    pub model: String,
    /// Time of the last record.
    pub last_ts: String,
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
    let bytes = fs::read(path).map_err(|e| StoreError::io(path, e))?;
    let (lines, mut truncated) = complete_lines(&bytes);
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
                if h.v != FORMAT_VERSION {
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
            Record::Turn(t) => {
                if t.base > messages.len() {
                    return Err(corrupt(
                        n,
                        format!(
                            "turn {} keeps {} messages but only {} exist",
                            t.turn,
                            t.base,
                            messages.len()
                        ),
                    ));
                }
                messages.truncate(t.base);
                messages.extend(t.messages.into_owned());
                turns = turns.max(t.turn);
                totals = t.totals;
                model = t.model;
                last_ts = t.ts;
            }
            Record::Reset { ts } => {
                messages.clear();
                last_ts = ts;
            }
            Record::Spec { ts, spec: s } => {
                spec = Some(s);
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
        truncated,
        valid_len,
        records,
        unparsed_tail,
    })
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub created: String,
    /// Time of the last record.
    pub last_active: String,
    pub turns: u64,
    pub model: String,
    /// The current spec (see [`LoadedSession::spec`]).
    pub spec: SessionSpec,
}

/// What a listing reads of a record: the message payload is skipped, not parsed.
#[derive(Deserialize)]
struct Slim {
    #[serde(rename = "type")]
    kind: String,
    ts: String,
    #[serde(default)]
    turn: u64,
}

/// Summarise one journal without replaying its messages.
pub fn summarize(path: &Path) -> Result<SessionSummary, StoreError> {
    let bytes = fs::read(path).map_err(|e| StoreError::io(path, e))?;
    let (lines, _) = complete_lines(&bytes);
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
    let mut turns = 0;
    let mut last_active = header.ts.clone();
    let mut spec = header.spec;
    for (_, _, line) in lines {
        // A broken line ends the listing of this file; `load` says what is wrong with it.
        let Ok(r) = serde_json::from_slice::<Slim>(line) else {
            break;
        };
        match r.kind.as_str() {
            "turn" => turns = turns.max(r.turn),
            "spec" => {
                if let Ok(Record::Spec { spec: s, .. }) = serde_json::from_slice(line) {
                    spec = s;
                }
            }
            _ => {}
        }
        last_active = r.ts;
    }
    Ok(SessionSummary {
        id: header.id,
        created: header.ts,
        last_active,
        turns,
        model: header.model,
        spec,
    })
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
        if path.extension().is_none_or(|x| x != "jsonl") {
            continue;
        }
        match summarize(&path) {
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
        assert_eq!(h["v"], 1);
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
