//! `workspace.import` and `workspace.export` (protocol 0.4, [`sandcrab_protocol::sync`]):
//! copy one directory tree into or out of the sandbox as a `sandcrab-tar-v1` archive, for
//! backends that cannot share a host directory with the guest.
//!
//! A connection whose **first** frame is one of the two verbs leaves frame mode, like a
//! tunnel: ack, then the archive as chunks, then one final frame. It gives back its
//! `max_connections` slot; [`SyncConfig::max_syncs`] bounds these connections instead.
//!
//! # Paths
//!
//! Only a path at or beneath a **sync root** (`crabd serve --sync-root <path>`, repeatable)
//! can be imported to or exported from. A daemon without sync roots refuses every path. A
//! component beneath the root that is a symlink is refused, never followed.
//!
//! # Hostile archives
//!
//! An import goes through `sandcrab_archive::unpack_safe` and nothing else: path traversal,
//! writes through a symlink, hard links, devices, FIFOs, setuid and setgid bits, duplicates,
//! a missing end-of-archive marker and everything over the limits reject the whole archive.
//! After the unpack the gzip trailer and the end chunk are checked too
//! (`DecompressReader::finish`, then `ChunkReader::finish`): the tar reader alone sees
//! neither. A refused or interrupted import leaves the target as it found it (empty, or
//! absent when the import created it), so it can be tried again.
//!
//! # Blocking work
//!
//! Packing and unpacking run on a blocking thread and talk to the connection through a
//! bounded channel, so the daemon never holds an archive in memory. A connection that sends
//! or takes nothing for [`SyncConfig::idle_timeout`] fails the sync.

use std::{
    fs,
    io::{self, BufWriter, Read, Write},
    os::unix::fs::lchown,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sandcrab_archive::{
    ChunkReader, ChunkWriter, CompressWriter, Compression, DecompressReader, IgnoreSet,
    PackOptions, PackStats, TreeScan, UnpackLimits, UnpackStats, pack_tree_with, scan_tree_with,
    unpack_safe,
};
use sandcrab_protocol::{
    METHOD_WORKSPACE_EXPORT, METHOD_WORKSPACE_IMPORT, ProtocolError, RequestId, RpcMessage,
    RpcRequest, RpcResponse, SyncCompression, SyncLimits, SyncOwner, WorkspaceExportAck,
    WorkspaceExportDone, WorkspaceExportParams, WorkspaceImportAck, WorkspaceImportDone,
    WorkspaceImportParams, init::archive, sync::MAX_CHUNK_LEN,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Semaphore, mpsc, watch},
};
use tracing::{debug, info, warn};

use crate::{codec, context::normalize_lexical};

/// Default [`SyncConfig::max_syncs`].
pub const DEFAULT_MAX_SYNCS: usize = 8;

/// The sync roots and the bounds of sync connections.
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// `--sync-root`: the only directories that can be imported to or exported from (each
    /// one itself, and anything beneath it). Absolute, without `..`, not `/`.
    pub roots: Vec<PathBuf>,
    /// Sync connections served at once (outside `max_connections`). One more is refused
    /// with `LIMIT_EXCEEDED`.
    pub max_syncs: usize,
    /// A sync whose connection carries no byte for this long has failed.
    pub idle_timeout: Duration,
    /// After an error final frame on an import: how long the connection stays open, reading
    /// and dropping what the host still sends, so the frame is not lost to a reset.
    pub linger: Duration,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            max_syncs: DEFAULT_MAX_SYNCS,
            idle_timeout: Duration::from_secs(120),
            linger: Duration::from_secs(2),
        }
    }
}

/// Serves the sync connections of one daemon.
#[derive(Debug)]
pub struct SyncService {
    config: SyncConfig,
    slots: Arc<Semaphore>,
    /// Paths with a sync in progress. Two syncs never overlap: a failed import empties its
    /// target, which must not be the tree another sync reads or fills.
    active: Arc<Mutex<Vec<PathBuf>>>,
}

/// A path's place in [`SyncService::active`], given back on drop.
struct Claim {
    active: Arc<Mutex<Vec<PathBuf>>>,
    path: PathBuf,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = active.iter().position(|p| *p == self.path) {
            active.swap_remove(at);
        }
    }
}

/// A sync root as `crabd` uses it: absolute, without `..`, not the root directory. Returned
/// normalised (no `.`, no doubled or trailing separator).
pub fn check_sync_root(root: &Path) -> io::Result<PathBuf> {
    let bad = |m: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("sync root `{}` {m}", root.display()),
        ))
    };
    if !root.is_absolute() {
        return bad("must be an absolute path");
    }
    if root
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return bad("must not contain `..`");
    }
    let normal = normalize_lexical(root);
    if normal.parent().is_none() {
        return bad("must not be the root directory");
    }
    Ok(normal)
}

impl SyncService {
    /// Checks the roots ([`check_sync_root`]) and that `max_syncs` is at least 1.
    pub fn new(mut config: SyncConfig) -> io::Result<Self> {
        if config.max_syncs == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_syncs must be at least 1",
            ));
        }
        config.roots = config
            .roots
            .iter()
            .map(|r| check_sync_root(r))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            slots: Arc::new(Semaphore::new(config.max_syncs)),
            active: Arc::default(),
            config,
        })
    }

    /// The sync roots, normalised.
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.config.roots
    }

    /// `guest_path` (already checked by the protocol crate: absolute, no `.` or `..`, not
    /// `/`) as a path at or beneath a sync root, and whether it exists. Every existing
    /// component beneath the root must be a real directory.
    fn resolve(&self, guest_path: &str) -> Result<(PathBuf, bool), ProtocolError> {
        let path = normalize_lexical(Path::new(guest_path));
        let Some(root) = self.config.roots.iter().find(|r| path.starts_with(r)) else {
            return Err(ProtocolError::PathNotAllowed(format!(
                "`{}` is not beneath a sync root of this daemon",
                path.display()
            )));
        };
        let rest = path.strip_prefix(root).unwrap_or(Path::new(""));
        let mut cur = root.clone();
        // The root itself, then each component beneath it.
        for part in std::iter::once(None).chain(rest.components().map(Some)) {
            let beneath = part.is_some();
            if let Some(part) = part {
                cur.push(part);
            }
            // The root may be reached through a symlink (the operator named it); nothing
            // beneath it may.
            let md = if beneath {
                fs::symlink_metadata(&cur)
            } else {
                fs::metadata(&cur)
            };
            match md {
                Ok(md) if md.is_dir() => {}
                Ok(md) if md.file_type().is_symlink() => {
                    return Err(ProtocolError::PathNotAllowed(format!(
                        "`{}` is a symlink",
                        cur.display()
                    )));
                }
                Ok(_) => {
                    return Err(ProtocolError::ExecutionFailed(format!(
                        "`{}` is not a directory",
                        cur.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((path, false)),
                Err(e) => {
                    return Err(ProtocolError::ExecutionFailed(format!(
                        "stat {}: {e}",
                        cur.display()
                    )));
                }
            }
        }
        Ok((path, true))
    }

    /// Claim `path` for one sync; refused while a sync of it, of a directory above it or of
    /// one beneath it is in progress.
    fn claim(&self, path: &Path) -> Result<Claim, ProtocolError> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(busy) = active
            .iter()
            .find(|p| p.starts_with(path) || path.starts_with(p))
        {
            return Err(ProtocolError::ExecutionFailed(format!(
                "a sync of `{}` is in progress",
                busy.display()
            )));
        }
        active.push(path.to_path_buf());
        Ok(Claim {
            active: Arc::clone(&self.active),
            path: path.to_path_buf(),
        })
    }

    /// Serve a connection whose first frame was `req` (see [`as_sync_verb`]).
    pub async fn serve<S>(
        &self,
        mut stream: S,
        req: RpcRequest,
        stop: watch::Receiver<bool>,
        peer: &str,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let id = req.id.clone();
        let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
            let e = ProtocolError::LimitExceeded {
                what: "syncs".into(),
                limit: self.config.max_syncs as u64,
            };
            refuse(&mut stream, id, &e, peer, &req.method).await;
            return;
        };
        let started = Instant::now();
        let outcome = if req.method == METHOD_WORKSPACE_IMPORT {
            match WorkspaceImportParams::from_request(&req) {
                Ok(p) => self.import(&mut stream, &id, p, stop).await,
                Err(e) => Err(Failure::Refused(e)),
            }
        } else {
            match WorkspaceExportParams::from_request(&req) {
                Ok(p) => self.export(&mut stream, &id, p, stop).await,
                Err(e) => Err(Failure::Refused(e)),
            }
        };
        // Before the connection closes: a host that saw the end may start its next sync.
        drop(slot);
        match outcome {
            Ok((entries, bytes)) => {
                info!(
                    %peer, method = %req.method, entries, bytes,
                    ms = started.elapsed().as_millis() as u64, "sync done"
                );
                let _ = stream.shutdown().await;
            }
            Err(Failure::Refused(e)) => refuse(&mut stream, id, &e, peer, &req.method).await,
            Err(Failure::Rejected(e)) => {
                // The host may still be sending chunks: answer, then read on for a moment so
                // the answer is not lost to a reset.
                refuse(&mut stream, id, &e, peer, &req.method).await;
                let mut sink = vec![0u8; 64 * 1024];
                let _ = tokio::time::timeout(self.config.linger, async {
                    while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
                })
                .await;
            }
            Err(Failure::Lost(why)) => {
                warn!(%peer, method = %req.method, %why, "sync failed; connection closed");
            }
        }
    }

    async fn import<S>(
        &self,
        stream: &mut S,
        id: &RequestId,
        p: WorkspaceImportParams,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(u64, u64), Failure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (target, exists) = self.resolve(&p.guest_path).map_err(Failure::Refused)?;
        let _claim = self.claim(&target).map_err(Failure::Refused)?;
        let created = {
            let target = target.clone();
            blocking(move || prepare_target(&target, exists))
                .await
                .map_err(Failure::Refused)?
        };
        debug!(target = %target.display(), mode = ?p.mode, "import accepted");
        let ack = WorkspaceImportAck {
            format: archive::FORMAT.to_owned(),
        };
        if let Err(e) = send(stream, id, ack.to_value()).await {
            discard(target, created).await;
            return Err(e);
        }

        let (tx, rx) = mpsc::channel::<Vec<u8>>(4);
        let job = {
            let (target, limits, owner) = (target.clone(), unpack_limits(&p.limits), p.owner);
            let compression = compression(p.compression);
            tokio::task::spawn_blocking(move || receive(rx, &target, compression, &limits, owner))
        };
        tokio::pin!(job);
        let mut tx = Some(tx);
        let mut lost = None;
        let mut buf = vec![0u8; MAX_CHUNK_LEN];
        let joined = loop {
            let step = tokio::select! {
                biased;
                j = &mut job => Step::Done(j),
                () = stopped(&mut stop), if tx.is_some() => Step::Stop,
                r = tokio::time::timeout(self.config.idle_timeout, stream.read(&mut buf)),
                    if tx.is_some() => Step::Read(r),
            };
            match step {
                Step::Done(j) => break j,
                Step::Stop => {
                    lost = Some("the daemon is shutting down".to_owned());
                    tx = None;
                }
                Step::Read(Ok(Ok(n))) if n > 0 => {
                    // Fails only when the unpacker is done (or gave up) reading.
                    if let Some(t) = &tx
                        && t.send(buf[..n].to_vec()).await.is_err()
                    {
                        tx = None;
                    }
                }
                Step::Read(Ok(Ok(_))) => {
                    lost = Some("the connection ended before the end chunk".to_owned());
                    tx = None;
                }
                Step::Read(Ok(Err(e))) => {
                    lost = Some(format!("read failed: {e}"));
                    tx = None;
                }
                Step::Read(Err(_)) => {
                    lost = Some("the connection was idle for too long".to_owned());
                    tx = None;
                }
            }
        };
        let result = match joined {
            Ok(r) => r,
            Err(e) => Err(ProtocolError::Internal(format!("import task failed: {e}"))),
        };
        match result {
            Ok(stats) => {
                let done = WorkspaceImportDone {
                    entries: stats.dirs + stats.files + stats.symlinks,
                    bytes: stats.bytes,
                };
                send(stream, id, done.to_value()).await?;
                Ok((done.entries, done.bytes))
            }
            Err(e) => {
                discard(target, created).await;
                Err(match lost {
                    Some(why) => Failure::Lost(format!("{why} ({e})")),
                    None => Failure::Rejected(e),
                })
            }
        }
    }

    async fn export<S>(
        &self,
        stream: &mut S,
        id: &RequestId,
        p: WorkspaceExportParams,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(u64, u64), Failure>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (root, exists) = self.resolve(&p.guest_path).map_err(Failure::Refused)?;
        let _claim = self.claim(&root).map_err(Failure::Refused)?;
        if !exists {
            return Err(Failure::Refused(ProtocolError::NotFound(
                root.display().to_string(),
            )));
        }
        let ignore = IgnoreSet::new(&p.ignore)
            .map_err(|e| Failure::Refused(ProtocolError::InvalidParams(e.to_string())))?;
        let opts = PackOptions {
            ignore,
            ..PackOptions::default()
        };
        // Stat-only: a tree over a limit is refused while an error can still be sent.
        let scan = {
            let (root, opts) = (root.clone(), opts.clone());
            blocking(move || {
                scan_tree_with(&root, &opts).map_err(|e| {
                    ProtocolError::ExecutionFailed(format!("cannot read {}: {e}", root.display()))
                })
            })
            .await
            .map_err(Failure::Refused)?
        };
        check_export(&scan, &p.limits).map_err(Failure::Refused)?;
        let ack = WorkspaceExportAck {
            format: archive::FORMAT.to_owned(),
            entries: scan.entries,
            bytes: scan.apparent_bytes,
        };
        send(stream, id, ack.to_value()).await?;

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
        let compression = compression(p.compression);
        let job = tokio::task::spawn_blocking(move || pack(&root, &opts, compression, tx));
        let mut lost = None;
        loop {
            let part = tokio::select! {
                biased;
                () = stopped(&mut stop) => {
                    lost = Some("the daemon is shutting down".to_owned());
                    break;
                }
                part = rx.recv() => part,
            };
            let Some(part) = part else { break };
            match tokio::time::timeout(self.config.idle_timeout, stream.write_all(&part)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    lost = Some(format!("write failed: {e}"));
                    break;
                }
                Err(_) => {
                    lost = Some("the host took no byte for too long".to_owned());
                    break;
                }
            }
        }
        // Closing the channel makes a packer that is still writing fail and return.
        drop(rx);
        let packed = match job.await {
            Ok(r) => r,
            Err(e) => Err(io::Error::other(format!("export task failed: {e}"))),
        };
        if let Some(why) = lost {
            return Err(Failure::Lost(why));
        }
        // A packer that failed sent no end chunk: the host sees a failed sync when the
        // connection closes. No frame can be sent in the middle of the chunks.
        let stats = packed.map_err(|e| Failure::Lost(format!("packing failed: {e}")))?;
        let done = WorkspaceExportDone {
            entries: stats.entries(),
            bytes: stats.bytes,
        };
        send(stream, id, done.to_value()).await?;
        Ok((done.entries, done.bytes))
    }
}

/// One turn of the import loop.
enum Step<J> {
    Done(J),
    Stop,
    Read(Result<io::Result<usize>, tokio::time::error::Elapsed>),
}

/// Resolves when the daemon shuts down (or its stop channel is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// How a sync ended without success.
enum Failure {
    /// Before the ack: answered with an error frame, then closed.
    Refused(ProtocolError),
    /// An import after the ack: answered with an error final frame, possibly before the host
    /// sent its end chunk.
    Rejected(ProtocolError),
    /// The connection is gone, or cannot carry a frame any more: closed without one.
    Lost(String),
}

/// The request if `payload` is a `workspace.import` or `workspace.export` request (params are
/// checked later).
#[must_use]
pub fn as_sync_verb(payload: &[u8]) -> Option<RpcRequest> {
    match RpcMessage::from_slice(payload) {
        Ok(RpcMessage::Request(req))
            if [METHOD_WORKSPACE_IMPORT, METHOD_WORKSPACE_EXPORT]
                .contains(&req.method.as_str()) =>
        {
            Some(req)
        }
        _ => None,
    }
}

async fn send<S: AsyncWrite + Unpin>(
    stream: &mut S,
    id: &RequestId,
    result: serde_json::Value,
) -> Result<(), Failure> {
    codec::write_frame(stream, &RpcResponse::success(id.clone(), result))
        .await
        .map_err(|e| Failure::Lost(format!("write failed: {e}")))
}

async fn refuse<S: AsyncWrite + Unpin>(
    stream: &mut S,
    id: RequestId,
    e: &ProtocolError,
    peer: &str,
    method: &str,
) {
    warn!(%peer, %method, error = %e, "sync refused");
    let _ = codec::write_frame(stream, &RpcResponse::failure(Some(id), e)).await;
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ProtocolError> + Send + 'static,
) -> Result<T, ProtocolError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(ProtocolError::Internal(format!("sync task failed: {e}"))))
}

fn compression(c: SyncCompression) -> Compression {
    match c {
        SyncCompression::None => Compression::None,
        SyncCompression::Gzip => Compression::Gzip,
    }
}

/// The caller's limits as the unpacker's. Modes are the host's own (it packed its own tree),
/// so nothing is masked beyond what `unpack_safe` always refuses or drops.
fn unpack_limits(l: &SyncLimits) -> UnpackLimits {
    UnpackLimits {
        max_entries: l.max_entries,
        max_total_bytes: l.max_bytes,
        max_file_bytes: l.max_file_bytes,
        umask: 0,
        ..UnpackLimits::default()
    }
}

/// The sender's half of the limits: refuse before the first byte what the receiver would
/// reject, with the codes of the wire contract.
fn check_export(scan: &TreeScan, l: &SyncLimits) -> Result<(), ProtocolError> {
    if scan.entries > l.max_entries {
        return Err(ProtocolError::LimitExceeded {
            what: "entries".into(),
            limit: l.max_entries,
        });
    }
    let file_cap = l.max_file_bytes.min(l.max_bytes);
    if let Some((_, size)) = &scan.largest_file
        && *size > file_cap
    {
        return Err(ProtocolError::TooLarge {
            size: *size,
            limit: file_cap,
        });
    }
    if scan.apparent_bytes > l.max_bytes {
        return Err(ProtocolError::TooLarge {
            size: scan.apparent_bytes,
            limit: l.max_bytes,
        });
    }
    Ok(())
}

/// Make the import target an existing, empty directory. Returns whether it was created.
fn prepare_target(target: &Path, exists: bool) -> Result<bool, ProtocolError> {
    let fail = |what: &str, e: io::Error| {
        ProtocolError::ExecutionFailed(format!("{what} {}: {e}", target.display()))
    };
    if !exists {
        fs::create_dir_all(target).map_err(|e| fail("cannot create", e))?;
        return Ok(true);
    }
    let mut entries = fs::read_dir(target).map_err(|e| fail("cannot read", e))?;
    if entries.next().is_some() {
        return Err(ProtocolError::ExecutionFailed(format!(
            "`{}` is not empty; an import needs an absent or an empty directory",
            target.display()
        )));
    }
    Ok(false)
}

/// Undo a failed import: empty the target, and remove it when the import created it.
async fn discard(target: PathBuf, created: bool) {
    let cleared = tokio::task::spawn_blocking(move || {
        for entry in fs::read_dir(&target)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        if created {
            fs::remove_dir(&target)?;
        }
        io::Result::Ok(())
    })
    .await;
    if let Ok(Err(e)) = cleared {
        warn!(error = %e, "could not clear the target of a failed import");
    }
}

/// The blocking half of an import: chunks → gzip → the safe unpacker, then the end of both
/// streams, then the owner.
fn receive(
    rx: mpsc::Receiver<Vec<u8>>,
    target: &Path,
    compression: Compression,
    limits: &UnpackLimits,
    owner: Option<SyncOwner>,
) -> Result<UnpackStats, ProtocolError> {
    let failed = |e: &dyn std::fmt::Display| ProtocolError::ExecutionFailed(e.to_string());
    let chunks = ChunkReader::new(ChannelReader::new(rx));
    let mut archive = DecompressReader::new(chunks, compression);
    let stats = unpack_safe(&mut archive, target, limits).map_err(|e| failed(&e))?;
    // The tar reader stopped at its end marker. Only these two see the gzip checksum and
    // the end chunk.
    let chunks = archive
        .finish()
        .map_err(|e| failed(&format_args!("archive rejected: {e}")))?;
    chunks
        .finish()
        .map_err(|e| failed(&format_args!("archive rejected: {e}")))?;
    if let Some(owner) = owner {
        give_tree(target, owner).map_err(|e| {
            failed(&format_args!(
                "cannot give the tree to {}:{}: {e}",
                owner.uid, owner.gid
            ))
        })?;
    }
    Ok(stats)
}

/// `lchown` the tree to `owner`, unless it is the daemon's own user (then it already is).
fn give_tree(root: &Path, owner: SyncOwner) -> io::Result<()> {
    let me = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    if me == (owner.uid, owner.gid) {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        lchown(&path, Some(owner.uid), Some(owner.gid))?;
        if fs::symlink_metadata(&path)?.is_dir() {
            for entry in fs::read_dir(&path)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

/// The blocking half of an export: the packer → gzip → chunks, each layer finished in turn,
/// so the end chunk is sent only after a complete archive.
fn pack(
    root: &Path,
    opts: &PackOptions,
    compression: Compression,
    tx: mpsc::Sender<Vec<u8>>,
) -> io::Result<PackStats> {
    // One message per chunk: the header and its payload leave together.
    let out = BufWriter::with_capacity(
        MAX_CHUNK_LEN + sandcrab_protocol::sync::CHUNK_HEADER_LEN,
        ChannelWriter(tx),
    );
    let mut archive = CompressWriter::new(ChunkWriter::new(out), compression);
    let stats = pack_tree_with(root, opts, &mut archive)?;
    archive.finish()?.finish()?.flush()?;
    Ok(stats)
}

/// `Read` over the bytes the connection task hands over. The end of the channel is the end
/// of the connection, which [`ChunkReader`] reports as a cut stream.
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

#[cfg(test)]
mod tests {
    use super::*;
    use sandcrab_protocol::codes;

    fn service(roots: &[&Path]) -> SyncService {
        SyncService::new(SyncConfig {
            roots: roots.iter().map(|r| r.to_path_buf()).collect(),
            ..SyncConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn sync_roots_are_checked_at_start() {
        for bad in ["relative", "", "/", "//", "/.", "/a/../b", "/a/.."] {
            assert!(check_sync_root(Path::new(bad)).is_err(), "{bad}");
        }
        assert_eq!(
            check_sync_root(Path::new("/work//./space/")).unwrap(),
            Path::new("/work/space")
        );
        assert!(
            SyncService::new(SyncConfig {
                max_syncs: 0,
                ..SyncConfig::default()
            })
            .is_err()
        );
    }

    #[test]
    fn sync_resolve_stays_beneath_a_root_and_follows_no_symlink() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let root = base.join("ws");
        fs::create_dir_all(root.join("app/src")).unwrap();
        fs::write(root.join("file"), b"").unwrap();
        fs::create_dir(base.join("outside")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), root.join("link")).unwrap();
        let s = service(&[&root]);
        let at = |rel: &str| format!("{}{rel}", root.display());

        assert_eq!(s.resolve(&at("")).unwrap(), (root.clone(), true));
        assert_eq!(
            s.resolve(&at("//app/src/")).unwrap(),
            (root.join("app/src"), true)
        );
        assert_eq!(
            s.resolve(&at("/app/new/deep")).unwrap(),
            (root.join("app/new/deep"), false)
        );

        // A sibling whose name starts like the root is not beneath it.
        for outside in [
            format!("{}2", root.display()),
            base.join("outside").display().to_string(),
            "/etc".to_owned(),
        ] {
            let e = s.resolve(&outside).unwrap_err();
            assert_eq!(e.code(), codes::PATH_NOT_ALLOWED, "{outside}: {e}");
        }
        for through in ["/link", "/link/x"] {
            let e = s.resolve(&at(through)).unwrap_err();
            assert_eq!(e.code(), codes::PATH_NOT_ALLOWED, "{through}: {e}");
        }
        assert_eq!(
            s.resolve(&at("/file/x")).unwrap_err().code(),
            codes::EXECUTION_FAILED
        );
        // No roots: nothing is allowed.
        assert_eq!(
            service(&[]).resolve(&at("")).unwrap_err().code(),
            codes::PATH_NOT_ALLOWED
        );
    }

    #[test]
    fn sync_export_limits_map_to_the_wire_codes() {
        let scan = TreeScan {
            entries: 10,
            apparent_bytes: 1000,
            largest_file: Some(("big".into(), 600)),
            ..TreeScan::default()
        };
        let limits = |max_bytes, max_entries, max_file_bytes| SyncLimits {
            max_bytes,
            max_entries,
            max_file_bytes,
        };
        check_export(&scan, &limits(1000, 10, 600)).unwrap();
        assert_eq!(
            check_export(&scan, &limits(1000, 9, 600)),
            Err(ProtocolError::LimitExceeded {
                what: "entries".into(),
                limit: 9
            })
        );
        assert_eq!(
            check_export(&scan, &limits(1000, 10, 599)),
            Err(ProtocolError::TooLarge {
                size: 600,
                limit: 599
            })
        );
        assert_eq!(
            check_export(&scan, &limits(999, 10, 600)),
            Err(ProtocolError::TooLarge {
                size: 1000,
                limit: 999
            })
        );
        // One file may not be larger than the whole.
        assert_eq!(
            check_export(&scan, &limits(500, 10, 600)),
            Err(ProtocolError::TooLarge {
                size: 600,
                limit: 500
            })
        );
    }

    #[test]
    fn sync_channel_writer_sends_one_message_per_chunk() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a"), vec![7u8; MAX_CHUNK_LEN + 1000]).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let stats = pack(t.path(), &PackOptions::default(), Compression::None, tx).unwrap();
        assert_eq!((stats.files, stats.bytes), (1, MAX_CHUNK_LEN as u64 + 1000));
        let mut parts = Vec::new();
        while let Ok(p) = rx.try_recv() {
            parts.push(p);
        }
        assert_eq!(
            parts[0].len(),
            MAX_CHUNK_LEN + 4,
            "header and payload together"
        );
        assert_eq!(
            parts.last().unwrap()[parts.last().unwrap().len() - 4..],
            [0; 4]
        );
        // And the reader takes it back.
        let (tx2, rx2) = mpsc::channel(64);
        for p in parts {
            tx2.try_send(p).unwrap();
        }
        drop(tx2);
        let out = tempfile::tempdir().unwrap();
        let stats = receive(
            rx2,
            out.path(),
            Compression::None,
            &UnpackLimits::default(),
            None,
        )
        .unwrap();
        assert_eq!(stats.files, 1);
        assert_eq!(
            fs::read(out.path().join("a")).unwrap().len(),
            MAX_CHUNK_LEN + 1000
        );
    }
}
