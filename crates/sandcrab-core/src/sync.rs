//! Workspace sync, host side: copy a host directory into a sandbox at spawn and back on
//! demand and at destroy, through `crabd`'s `workspace.import` and `workspace.export`
//! (protocol 0.4, [`sandcrab_protocol::sync`]). For backends that cannot share a host
//! directory with the guest ([`crate::BackendCapabilities::supports_sync`]).
//!
//! # Layers
//!
//! - [`SyncEngine`] moves one tree over one fresh connection of any [`Connector`]:
//!   [`SyncEngine::import`] packs a host directory into the guest, [`SyncEngine::export`]
//!   unpacks a guest directory into a **staging** directory on the host. It holds the
//!   limits, the deadline and the server-wide cap on concurrent syncs ([`SyncConfig`]).
//! - [`commit`](mod@commit) turns a staging directory into the content of the host
//!   directory, and fingerprints a host tree.
//! - [`crate::SandboxManager`] decides which mounts are synced, copies them in at spawn,
//!   and owns the rules for conflicts and partial failure ([`crate::Sandbox::sync_out`],
//!   [`crate::Sandbox::destroy_with`]).
//!
//! # A guest is hostile
//!
//! "The guest" is whoever answers on the sandbox port. The token that authenticates the
//! port is readable by the sandbox user, who can stop `crabd` and listen in its place, so
//! every byte of an export was written by the code the sandbox runs (review N1). Nothing
//! below trusts it: not the ack, not the sizes it announces, not the archive.
//!
//! What comes back from a sandbox is unpacked by `sandcrab_archive::unpack_safe` and nothing
//! else, into a staging directory that is not the host directory: a path with `..`, an
//! absolute path, a hard link, a device, a write through a symlink, a missing end of archive
//! and everything over the limits reject the whole archive, and the host directory is not
//! touched. After the unpack the gzip trailer and the end chunk are checked, then the final
//! frame is read; a connection that ends before it is a failed sync.
//!
//! # Blocking work
//!
//! `sandcrab-archive` is blocking `std::io`. Packing and unpacking run on a blocking thread
//! and talk to the connection through a bounded channel of chunks, so an archive is never
//! held in memory, and every sync runs under a deadline ([`SyncConfig::deadline_for`]).

mod commit;
#[cfg(test)]
mod tests;

use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sandcrab_archive::{
    ChunkReader, ChunkWriter, CompressWriter, Compression, DecompressReader, IgnoreSet,
    PackOptions, PackStats, TreeScan, UnpackLimits, UnpackStats, pack_tree_with, scan_tree_with,
};
use sandcrab_protocol::sync::{
    CHUNK_HEADER_LEN, MAX_CHUNK_LEN, SyncMode, WorkspaceExportAck, WorkspaceExportDone,
    WorkspaceExportParams, WorkspaceImportAck, WorkspaceImportDone, WorkspaceImportParams,
    parse_chunk_header,
};
use sandcrab_protocol::{HelloResult, ProtocolError, RpcRequest, encode_frame, features};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;

pub use commit::{
    TreeFingerprint, commit, commit_guarded, commit_ignoring, fingerprint, fingerprint_ignoring,
    fresh_staging, is_git_control_path, mirror_apply, mirror_apply_ignoring, staging_dir,
};
pub use sandcrab_protocol::sync::{SyncCompression, SyncLimits};

use crate::client::{BoxedStream, Connector, read_one_response};
use crate::{Result, SandboxError};

/// Default [`SyncConfig::max_concurrent`].
pub const DEFAULT_MAX_CONCURRENT_SYNCS: usize = 8;
/// Default [`SyncConfig::base_deadline`].
pub const DEFAULT_SYNC_BASE_DEADLINE: Duration = Duration::from_secs(30);
/// Default [`SyncConfig::min_bytes_per_sec`]: 1 MiB, so one more second per MiB.
pub const DEFAULT_SYNC_MIN_BYTES_PER_SEC: u64 = 1024 * 1024;
/// Default [`SyncConfig::destroy_attempts`].
pub const DEFAULT_DESTROY_SYNC_ATTEMPTS: u32 = 3;
/// Default [`SyncConfig::expiry_attempts`].
pub const DEFAULT_EXPIRY_SYNC_ATTEMPTS: u32 = 2;

/// After a failed write of an import: how long to wait for the error frame `crabd` may
/// have sent before it closed.
const ERROR_FRAME_WAIT: Duration = Duration::from_secs(3);
/// Chunks in flight between the connection and the blocking packer or unpacker (about
/// 1 MiB).
const CHANNEL_CHUNKS: usize = 4;

/// Limits, deadlines and retry counts of workspace sync, for a whole manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    /// Bounds on one mount (uncompressed): bytes of file content, entries, bytes of one
    /// file. Checked by a stat-only walk before the first byte is sent, and again by the
    /// receiver.
    pub limits: SyncLimits,
    /// Syncs at once, for the whole manager. One more waits for a slot.
    pub max_concurrent: usize,
    /// How the archive travels. Gzip (level 1) by default: the only backend that syncs
    /// today bills traffic.
    pub compression: SyncCompression,
    /// Fixed part of the deadline of one sync.
    pub base_deadline: Duration,
    /// Throughput the deadline assumes on top of [`Self::base_deadline`].
    pub min_bytes_per_sec: u64,
    /// How long opening the sync connection may take.
    pub connect_timeout: Duration,
    /// Attempts to copy a mount back at an explicit destroy before the destroy fails and
    /// the sandbox stays.
    pub destroy_attempts: u32,
    /// Attempts at TTL expiry and at shutdown, after which the sandbox is destroyed anyway
    /// and the mount is reported lost.
    pub expiry_attempts: u32,
    /// Where trees from a guest are staged before they are committed to a host directory
    /// (a `ManagedDir` without ignore patterns is staged beside itself instead). `None`:
    /// `sync-staging` in the workspace registry's state root. Must be private to the
    /// server's user.
    pub staging_root: Option<PathBuf>,
    /// Let a copy back write git's control files on the host (`hooks/`, `config`,
    /// `config.worktree` and `commondir` of a `.git` directory, see
    /// [`is_git_control_path`]). Off by default: a sandbox that could write them would run
    /// code on the host at the user's next `git commit`, so a mirrored copy back leaves the
    /// host's copies as they are and logs a warning when the sandbox changed them.
    pub allow_git_control_writes: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            limits: SyncLimits::default(),
            max_concurrent: DEFAULT_MAX_CONCURRENT_SYNCS,
            compression: SyncCompression::Gzip,
            base_deadline: DEFAULT_SYNC_BASE_DEADLINE,
            min_bytes_per_sec: DEFAULT_SYNC_MIN_BYTES_PER_SEC,
            connect_timeout: Duration::from_secs(10),
            destroy_attempts: DEFAULT_DESTROY_SYNC_ATTEMPTS,
            expiry_attempts: DEFAULT_EXPIRY_SYNC_ATTEMPTS,
            staging_root: None,
            allow_git_control_writes: false,
        }
    }
}

impl SyncConfig {
    /// Deadline of a sync that carries `bytes` of file content:
    /// `base_deadline + bytes / min_bytes_per_sec` (30 s plus 1 s per MiB by default).
    #[must_use]
    pub fn deadline_for(&self, bytes: u64) -> Duration {
        self.base_deadline
            .saturating_add(Duration::from_secs(bytes / self.min_bytes_per_sec.max(1)))
    }

    /// Every limit and count is at least 1.
    pub fn validate(&self) -> Result<()> {
        let l = &self.limits;
        for (name, v) in [
            ("limits.max_bytes", l.max_bytes),
            ("limits.max_entries", l.max_entries),
            ("limits.max_file_bytes", l.max_file_bytes),
            ("max_concurrent", self.max_concurrent as u64),
            ("min_bytes_per_sec", self.min_bytes_per_sec),
            ("destroy_attempts", u64::from(self.destroy_attempts)),
            ("expiry_attempts", u64::from(self.expiry_attempts)),
        ] {
            if v == 0 {
                return Err(SandboxError::InvalidConfig(format!(
                    "sync: `{name}` must be at least 1"
                )));
            }
        }
        Ok(())
    }

    fn unpack_limits(&self) -> UnpackLimits {
        // Modes from a guest are masked with the default umask (`mask_mode`).
        UnpackLimits {
            max_entries: self.limits.max_entries,
            max_total_bytes: self.limits.max_bytes,
            max_file_bytes: self.limits.max_file_bytes,
            ..UnpackLimits::default()
        }
    }

    fn archive_compression(&self) -> Compression {
        match self.compression {
            SyncCompression::None => Compression::None,
            SyncCompression::Gzip => Compression::Gzip,
        }
    }
}

/// One directory tree to sync: where it is on the host and in the guest.
#[derive(Debug, Clone)]
pub struct SyncTarget {
    /// The host directory. The caller has verified it ([`crate::verify_workspace_root`]).
    pub host_root: PathBuf,
    /// Absolute guest path; a sync root of the sandbox's `crabd`, or beneath one.
    pub guest_path: PathBuf,
    /// Sent as `mode: "ro"` on import: the backend seals the tree afterwards.
    pub read_only: bool,
    /// Paths (relative to the root) left out in both directions.
    pub ignore: IgnoreSet,
}

/// What one sync carried.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStats {
    /// Regular files.
    pub files: u64,
    /// Directories, files and symlinks.
    pub entries: u64,
    /// Bytes of file content, uncompressed.
    pub bytes: u64,
}

impl From<&PackStats> for SyncStats {
    fn from(s: &PackStats) -> Self {
        Self {
            files: s.files,
            entries: s.entries(),
            bytes: s.bytes,
        }
    }
}

impl From<&UnpackStats> for SyncStats {
    fn from(s: &UnpackStats) -> Self {
        Self {
            files: s.files,
            entries: s.dirs + s.files + s.symlinks,
            bytes: s.bytes,
        }
    }
}

/// Whether the `crabd` that answered `hello` serves `workspace.import` and
/// `workspace.export`.
#[must_use]
pub fn guest_supports_sync(hello: &HelloResult) -> bool {
    hello.features.iter().any(|f| f == features::WORKSPACE_SYNC)
}

/// Moves trees between the host and sandboxes. Cheap to clone; clones share the cap on
/// concurrent syncs.
#[derive(Debug, Clone)]
pub struct SyncEngine {
    config: Arc<SyncConfig>,
    slots: Arc<Semaphore>,
}

impl SyncEngine {
    pub fn new(config: SyncConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            slots: Arc::new(Semaphore::new(config.max_concurrent)),
            config: Arc::new(config),
        })
    }

    #[must_use]
    pub fn config(&self) -> &SyncConfig {
        &self.config
    }

    /// Stat-only walk of the host tree, checked against the limits: what an import would
    /// send. Over a limit it is [`SandboxError::TooLarge`], naming the limit. Call it before
    /// a sandbox is created, so an oversized mount costs nothing.
    pub async fn scan(&self, target: &SyncTarget) -> Result<TreeScan> {
        let (root, opts) = (target.host_root.clone(), host_pack_options(&target.ignore));
        let limits = self.config.unpack_limits();
        blocking(move || {
            let scan = scan_tree_with(&root, &opts).map_err(|e| SandboxError::io_at(&root, e))?;
            sandcrab_archive::check_limits(&scan, &limits).map_err(|e| {
                SandboxError::TooLarge(format!("`{}` is over a sync limit: {e}", root.display()))
            })?;
            Ok(scan)
        })
        .await
    }

    /// Copy the host tree into the guest directory, which must be absent or empty
    /// (`workspace.import` on a fresh connection). `expected_bytes` (from [`Self::scan`])
    /// sizes the deadline. On any error the guest has emptied its target again.
    pub async fn import(
        &self,
        connector: &dyn Connector,
        target: &SyncTarget,
        expected_bytes: u64,
    ) -> Result<SyncStats> {
        let _slot = self.slot().await?;
        let budget = self.config.deadline_for(expected_bytes);
        import_tree(connector, target, &self.config, budget).await
    }

    /// Copy the guest directory into `staging`, an existing, empty, private directory
    /// (`workspace.export` on a fresh connection). The archive is hostile input: on any
    /// error `staging` is left partially filled and the caller discards it. Nothing else on
    /// the host is written.
    pub async fn export(
        &self,
        connector: &dyn Connector,
        target: &SyncTarget,
        staging: &Path,
    ) -> Result<SyncStats> {
        let _slot = self.slot().await?;
        export_tree(connector, target, staging, &self.config).await
    }

    async fn slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        self.slots
            .acquire()
            .await
            .map_err(|_| SandboxError::Unavailable("the sync engine is shut down".into()))
    }
}

/// How the host packs its own tree: `lost+found` at the root is ordinary content here.
fn host_pack_options(ignore: &IgnoreSet) -> PackOptions {
    PackOptions {
        ignore: ignore.clone(),
        include_root_lost_found: true,
        ..PackOptions::default()
    }
}

fn guest_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        SandboxError::InvalidConfig(format!("guest path `{}` is not UTF-8", path.display()))
    })
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(SandboxError::Workspace(format!("sync task failed: {e}"))))
}

fn timed_out(what: &str, guest: &str, after: Duration) -> SandboxError {
    SandboxError::Timeout {
        what: format!("{what} of `{guest}`"),
        after,
    }
}

fn answer(resp: Result<sandcrab_protocol::RpcResponse>) -> Result<Value> {
    Ok(resp?.into_result()?)
}

fn check_format(format: &str) -> Result<()> {
    if format == sandcrab_protocol::init::archive::FORMAT {
        Ok(())
    } else {
        Err(SandboxError::Transport(format!(
            "crabd offered archive format `{format}`, expected `{}`",
            sandcrab_protocol::init::archive::FORMAT
        )))
    }
}

/// Open a fresh connection, send the verb as its first frame and read the first answer:
/// the ack's `result`, or `crabd`'s error.
async fn open_verb(
    connector: &dyn Connector,
    request: &RpcRequest,
    connect_timeout: Duration,
    deadline: Instant,
) -> Result<(BoxedStream, Value)> {
    let method = &request.method;
    let connect_by = deadline.min(Instant::now() + connect_timeout);
    let mut stream = match tokio::time::timeout_at(connect_by, connector.connect()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(SandboxError::Unavailable(format!(
                "cannot connect to crabd for {method}: {e}"
            )));
        }
        Err(_) => {
            return Err(SandboxError::Unavailable(format!(
                "connecting to crabd for {method} timed out"
            )));
        }
    };
    let frame = encode_frame(request).map_err(ProtocolError::from)?;
    let exchange = async {
        stream
            .write_all(&frame)
            .await
            .map_err(|e| SandboxError::Transport(format!("send {method}: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| SandboxError::Transport(format!("send {method}: {e}")))?;
        answer(read_one_response(&mut stream).await)
    };
    match tokio::time::timeout_at(deadline, exchange).await {
        Ok(Ok(ack)) => Ok((stream, ack)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(SandboxError::Transport(format!(
            "crabd did not answer {method} in time"
        ))),
    }
}

/// How the sending half of an import ended.
enum Sent {
    /// Every chunk and the end chunk were written. `Some`: the final frame is already here.
    Complete(Option<Result<Value>>),
    /// `crabd` answered while chunks were still to be sent.
    Answered(Result<Value>),
    WriteFailed(io::Error),
}

async fn import_tree(
    connector: &dyn Connector,
    target: &SyncTarget,
    config: &SyncConfig,
    budget: Duration,
) -> Result<SyncStats> {
    let guest = guest_str(&target.guest_path)?;
    let mut params = WorkspaceImportParams::new(guest);
    params.mode = if target.read_only {
        SyncMode::ReadOnly
    } else {
        SyncMode::ReadWrite
    };
    params.compression = config.compression;
    params.limits = config.limits;
    params.validate()?;

    let deadline = Instant::now() + budget;
    let (stream, ack) = open_verb(
        connector,
        &params.to_request(1),
        config.connect_timeout,
        deadline,
    )
    .await?;
    check_format(&WorkspaceImportAck::from_value(ack)?.format)?;

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CHUNKS);
    let job = {
        let (root, opts) = (target.host_root.clone(), host_pack_options(&target.ignore));
        let compression = config.archive_compression();
        tokio::task::spawn_blocking(move || pack(&root, &opts, compression, tx))
    };
    let (mut r, mut w) = tokio::io::split(stream);
    // The final frame. It can arrive before the end chunk was sent (a refused archive), so
    // it is read while the chunks are written.
    let mut final_frame = std::pin::pin!(read_one_response(&mut r));
    let sending = async {
        let mut early: Option<Result<Value>> = None;
        loop {
            let part = tokio::select! {
                biased;
                resp = &mut final_frame, if early.is_none() => {
                    let resp = answer(resp);
                    if resp.is_err() {
                        return Sent::Answered(resp);
                    }
                    early = Some(resp);
                    continue;
                }
                part = rx.recv() => part,
            };
            let Some(part) = part else {
                return Sent::Complete(early);
            };
            if let Some(resp) = early {
                return Sent::Answered(resp);
            }
            tokio::select! {
                biased;
                resp = &mut final_frame => return Sent::Answered(answer(resp)),
                res = write_part(&mut w, &part) => {
                    if let Err(e) = res {
                        return Sent::WriteFailed(e);
                    }
                }
            }
        }
    };
    let sent = tokio::time::timeout_at(deadline, sending).await;
    // A packer that is still writing fails on the closed channel and returns.
    drop(rx);
    let packed = job
        .await
        .unwrap_or_else(|e| Err(io::Error::other(format!("import task failed: {e}"))));

    let early_answer =
        || SandboxError::Transport("crabd answered the import before the archive ended".into());
    let done = match sent {
        Err(_) => return Err(timed_out("the copy into the sandbox", guest, budget)),
        Ok(Sent::Answered(resp)) => return Err(resp.err().unwrap_or_else(early_answer)),
        Ok(Sent::WriteFailed(e)) => {
            // `crabd` closes after it refused an archive; its reason is one frame away.
            return Err(
                match tokio::time::timeout(ERROR_FRAME_WAIT, &mut final_frame)
                    .await
                    .map(answer)
                {
                    Ok(Err(refused @ SandboxError::Protocol(_))) => refused,
                    _ => SandboxError::Transport(format!("sending the archive failed: {e}")),
                },
            );
        }
        Ok(Sent::Complete(early)) => {
            // A failed pack sent no end chunk; closing the connection makes the guest undo.
            let stats = packed.map_err(|e| SandboxError::io_at(&target.host_root, e))?;
            let resp = match early {
                Some(resp) => resp,
                None => match tokio::time::timeout_at(deadline, &mut final_frame).await {
                    Ok(resp) => answer(resp),
                    Err(_) => {
                        return Err(timed_out("the copy into the sandbox", guest, budget));
                    }
                },
            };
            WorkspaceImportDone::from_value(resp?)?;
            SyncStats::from(&stats)
        }
    };
    Ok(done)
}

async fn write_part<W: AsyncWrite + Unpin>(w: &mut W, part: &[u8]) -> io::Result<()> {
    w.write_all(part).await?;
    w.flush().await
}

/// The blocking half of an import: the packer, then gzip, then chunks, each layer finished
/// in turn, so the end chunk is sent only after a complete archive.
fn pack(
    root: &Path,
    opts: &PackOptions,
    compression: Compression,
    tx: mpsc::Sender<Vec<u8>>,
) -> io::Result<PackStats> {
    // One message per chunk: the header and its payload leave together.
    let out = BufWriter::with_capacity(MAX_CHUNK_LEN + CHUNK_HEADER_LEN, ChannelWriter(tx));
    let mut archive = CompressWriter::new(ChunkWriter::new(out), compression);
    let stats = pack_tree_with(root, opts, &mut archive)?;
    archive.finish()?.finish()?.flush()?;
    Ok(stats)
}

/// Why the chunks of an export stopped arriving.
enum PumpError {
    /// The unpacker ended (it rejected the archive); its own error says why.
    Stopped,
    Read(io::Error),
    Bad(String),
}

async fn export_tree(
    connector: &dyn Connector,
    target: &SyncTarget,
    staging: &Path,
    config: &SyncConfig,
) -> Result<SyncStats> {
    let guest = guest_str(&target.guest_path)?;
    let mut params = WorkspaceExportParams::new(guest);
    params.ignore = target.ignore.patterns().to_vec();
    params.compression = config.compression;
    params.limits = config.limits;
    params.validate()?;

    // The guest walks the tree before it acks.
    let ack_deadline = Instant::now() + config.base_deadline;
    let (mut stream, ack) = open_verb(
        connector,
        &params.to_request(1),
        config.connect_timeout,
        ack_deadline,
    )
    .await?;
    let ack = WorkspaceExportAck::from_value(ack)?;
    check_format(&ack.format)?;
    // The guest checked the limits itself; a guest that announces more is not believed
    // either way, and the unpacker enforces them on what really arrives.
    if ack.bytes > config.limits.max_bytes || ack.entries > config.limits.max_entries {
        return Err(SandboxError::TooLarge(format!(
            "`{guest}` in the sandbox holds {} entries and {} bytes, over the sync limits \
             ({} entries, {} bytes)",
            ack.entries, ack.bytes, config.limits.max_entries, config.limits.max_bytes
        )));
    }
    let budget = config.deadline_for(ack.bytes);
    let deadline = Instant::now() + budget;

    let (tx, rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CHUNKS);
    let job = {
        let (staging, ignore) = (staging.to_path_buf(), target.ignore.clone());
        let (compression, limits) = (config.archive_compression(), config.unpack_limits());
        tokio::task::spawn_blocking(move || receive(rx, &staging, compression, &limits, &ignore))
    };
    let pumped = tokio::time::timeout_at(deadline, pump(&mut stream, &tx)).await;
    // The end of the channel is the end of the stream for the unpacker. It is always
    // joined, so nothing writes to `staging` once this function has returned.
    drop(tx);
    let unpacked = job
        .await
        .unwrap_or_else(|e| Err(SandboxError::Workspace(format!("export task failed: {e}"))));
    match pumped {
        Err(_) => return Err(timed_out("the copy out of the sandbox", guest, budget)),
        Ok(Err(PumpError::Stopped)) => {
            return Err(unpacked.err().unwrap_or_else(|| {
                SandboxError::Workspace(
                    "archive rejected: the sandbox sent data after the end of the archive".into(),
                )
            }));
        }
        Ok(Err(PumpError::Read(e))) => {
            return Err(SandboxError::Transport(format!(
                "the connection ended before the archive did: {e}"
            )));
        }
        Ok(Err(PumpError::Bad(why))) => {
            return Err(SandboxError::Workspace(format!("archive rejected: {why}")));
        }
        Ok(Ok(())) => {}
    }
    let stats = unpacked?;
    // Only the final frame says the guest packed all of it.
    let done = match tokio::time::timeout_at(deadline, read_one_response(&mut stream)).await {
        Ok(resp) => answer(resp)?,
        Err(_) => return Err(timed_out("the copy out of the sandbox", guest, budget)),
    };
    WorkspaceExportDone::from_value(done)?;
    Ok(SyncStats::from(&stats))
}

/// Hand the chunks of an export to the unpacker, up to and including the end chunk, and not
/// one byte more: the final frame follows on the same connection. The headers are checked
/// here to find the end, and again by the unpacker's `ChunkReader`.
async fn pump<R: AsyncRead + Unpin>(
    r: &mut R,
    tx: &mpsc::Sender<Vec<u8>>,
) -> std::result::Result<(), PumpError> {
    loop {
        let mut header = [0u8; CHUNK_HEADER_LEN];
        r.read_exact(&mut header).await.map_err(PumpError::Read)?;
        let len = parse_chunk_header(header).map_err(|e| PumpError::Bad(e.to_string()))?;
        tx.send(header.to_vec())
            .await
            .map_err(|_| PumpError::Stopped)?;
        let Some(len) = len else {
            return Ok(());
        };
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload).await.map_err(PumpError::Read)?;
        tx.send(payload).await.map_err(|_| PumpError::Stopped)?;
    }
}

/// The blocking half of an export: chunks, then gzip, then the safe unpacker, then the end
/// of both streams (the tar reader alone sees neither the gzip checksum nor the end chunk).
fn receive(
    rx: mpsc::Receiver<Vec<u8>>,
    staging: &Path,
    compression: Compression,
    limits: &UnpackLimits,
    ignore: &IgnoreSet,
) -> Result<UnpackStats> {
    let rejected = |e: io::Error| SandboxError::Workspace(format!("archive rejected: {e}"));
    let chunks = ChunkReader::new(ChannelReader::new(rx));
    let mut archive = DecompressReader::new(chunks, compression);
    let stats = crate::archive::unpack_safe_ignoring(&mut archive, staging, limits, ignore)?;
    let chunks = archive.finish().map_err(rejected)?;
    chunks.finish().map_err(rejected)?;
    Ok(stats)
}

/// `Read` over the bytes the connection task hands over. The end of the channel is the end
/// of the connection, which `ChunkReader` reports as a cut stream.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            cur: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.cur.len() {
            match self.rx.blocking_recv() {
                Some(next) => {
                    self.cur = next;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// `Write` into the connection task (backpressure through the bounded channel).
struct ChannelWriter(mpsc::Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.blocking_send(buf.to_vec()).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the sync connection is gone")
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What to do when the host tree of an ad-hoc mount changed since it was copied in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    /// Refuse the copy back of that mount ([`SyncStatus::Conflict`]).
    #[default]
    Refuse,
    /// Copy back anyway: the sandbox's tree replaces the host's.
    Overwrite,
}

/// Options of [`crate::Sandbox::sync_out`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOutOptions {
    /// Guest paths of the mounts to copy back. `None`: every read-write synced mount.
    #[serde(default)]
    pub mounts: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub on_conflict: OnConflict,
}

/// How the copy back of one mount ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// Committed to the host directory.
    Synced,
    /// Refused: the host tree changed since it was copied in. The host is untouched.
    Conflict,
    /// Failed. Staging was discarded and the host is untouched; it can be tried again.
    Failed,
}

/// The copy back of one mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSyncReport {
    pub guest_path: PathBuf,
    pub host_path: PathBuf,
    /// Regular files copied back (0 unless [`SyncStatus::Synced`]).
    pub files: u64,
    /// Directories, files and symlinks copied back.
    pub entries: u64,
    /// Bytes of file content copied back.
    pub bytes: u64,
    pub status: SyncStatus,
    /// Why, unless [`SyncStatus::Synced`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of [`crate::Sandbox::sync_out`]: one entry per mount, in mount order. Mounts are
/// independent: one that failed does not undo another that was committed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub mounts: Vec<MountSyncReport>,
}

impl SyncReport {
    /// Every listed mount was committed.
    #[must_use]
    pub fn all_synced(&self) -> bool {
        self.mounts.iter().all(|m| m.status == SyncStatus::Synced)
    }

    /// The mounts that were not committed.
    pub fn unsynced(&self) -> impl Iterator<Item = &MountSyncReport> {
        self.mounts
            .iter()
            .filter(|m| m.status != SyncStatus::Synced)
    }

    /// `Ok(self)` when every mount was committed, else [`SandboxError::SyncFailed`] naming
    /// each mount that was not.
    pub fn into_result(self) -> Result<Self> {
        if self.all_synced() {
            return Ok(self);
        }
        let why: Vec<String> = self
            .unsynced()
            .map(|m| {
                format!(
                    "`{}`: {}",
                    m.guest_path.display(),
                    m.error.as_deref().unwrap_or("not synced")
                )
            })
            .collect();
        Err(SandboxError::SyncFailed(why.join("; ")))
    }
}

/// Whether a destroy copies the read-write synced mounts back first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestroySync {
    /// Copy back first. When that fails the destroy fails with
    /// [`SandboxError::SyncFailed`] and the sandbox stays until its TTL: it holds the only
    /// copy of the work.
    #[default]
    Required,
    /// Destroy without copying back. What the sandbox changed is discarded.
    Skip,
}

/// Options of [`crate::Sandbox::destroy_with`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroyOptions {
    #[serde(default)]
    pub sync: DestroySync,
}

impl DestroyOptions {
    /// Destroy without copying anything back.
    #[must_use]
    pub fn skip_sync() -> Self {
        Self {
            sync: DestroySync::Skip,
        }
    }
}

/// A read-write synced mount whose sandbox ended without a committed copy back. The host
/// copy is intact and as old as the last committed sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostMount {
    pub guest_path: PathBuf,
    pub host_path: PathBuf,
    /// Name of the registered workspace; `None` for an ad-hoc host mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// A synced mount of a live sandbox ([`crate::Sandbox::synced_mounts`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedMountInfo {
    pub guest_path: PathBuf,
    pub host_path: PathBuf,
    pub mode: crate::MountMode,
    /// Name of the registered workspace; `None` for an ad-hoc host mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The ignore patterns of the mount.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
}
