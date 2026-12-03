//! Workspace drives (design §5): the host directory stays the source of truth.
//!
//! - **Attach** ([`build_image`]): pack the host tree into a `sandcrab-tar-v1`-style tar
//!   ([`pack_dir`], the shared packer of `sandcrab-archive`: symlinks stored not followed,
//!   special files skipped, setuid/setgid dropped, ownership normalised to the guest user)
//!   and `mke2fs -d` it into an ext4 image.
//!   Read-only images are cached per (generation, tree fingerprint, owner)
//!   ([`cached_ro_image`]) and shared by every sandbox that mounts that generation.
//! - **Sync-back** ([`receive_export`] + [`commit`]): the guest streams the rw tree back over
//!   vsock; [`sandcrab_core::archive::unpack_safe`] writes it into an empty staging dir, then
//!   it is committed: a `ManagedDir` by an atomic directory swap, a `HostDir` by an in-place
//!   mirror-apply (non-atomic; documented). Staging, commit and mirror-apply are the shared
//!   code of [`sandcrab_core::sync`], re-exported here under the names this backend used.
//!
//! Everything here is blocking; callers use `spawn_blocking`.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sandcrab_core::archive::{PackOptions, UnpackLimits, UnpackStats, pack_tree_with, unpack_safe};
pub use sandcrab_core::sync::{
    commit, fresh_staging, mirror_apply, mirror_apply_ignoring, staging_dir,
};
use sandcrab_core::{Result, SandboxError};
use sha2::{Digest, Sha256};

use crate::rootfs::mkfs::{self, MkfsParams, MkfsStrategy};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// What [`pack_dir`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackStats {
    pub dirs: u64,
    pub files: u64,
    pub symlinks: u64,
    /// File content bytes.
    pub bytes: u64,
    /// Sockets, FIFOs, devices and entries on another filesystem.
    pub skipped: u64,
}

impl PackStats {
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.dirs + self.files + self.symlinks
    }
}

impl From<sandcrab_core::archive::PackStats> for PackStats {
    fn from(s: sandcrab_core::archive::PackStats) -> Self {
        Self {
            dirs: s.dirs,
            files: s.files,
            symlinks: s.symlinks,
            bytes: s.bytes,
            skipped: s.skipped_special + s.skipped_other_fs,
        }
    }
}

/// Pack the tree under `root` (not included itself) into a tar on `w`, with every entry
/// owned by `owner`. Never follows symlinks; stays on `root`'s filesystem; deterministic
/// (byte-ordered pre-order walk). This is the shared packer (`sandcrab-archive`) with an
/// owner; unlike a guest export it keeps a `lost+found` at the root, which on the host is
/// ordinary content.
pub fn pack_dir<W: Write>(root: &Path, owner: (u32, u32), w: W) -> io::Result<PackStats> {
    let opts = PackOptions {
        owner: Some(owner),
        include_root_lost_found: true,
        ..PackOptions::default()
    };
    pack_tree_with(root, &opts, w).map(Into::into)
}

/// Cheap change detector for a tree: entry count, total size, newest mtime/ctime (ns),
/// hashed. Catches out-of-band edits of a `HostDir` between generations. The walk is
/// [`sandcrab_core::sync::fingerprint`]; the hash of its text form is the cache key this
/// backend has always used.
pub fn fingerprint(root: &Path) -> io::Result<String> {
    let fp = sandcrab_core::sync::fingerprint(root)?;
    let mut h = Sha256::new();
    h.update(fp.to_string());
    Ok(crate::hash::to_hex(&h.finalize())[..16].to_owned())
}

/// Image geometry for a workspace drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSize {
    pub bytes: u64,
    pub inodes: u64,
}

/// Read-write: `max(2 × content, content + 1 GiB, quota)` (sparse, so the headroom is free
/// until used), inodes `max(bytes / 16 KiB, 2 × entries + 4096)`. Read-only: the rootfs
/// policy (`content × 1.15 + 64 MiB`, no headroom). Both rounded up to 64 MiB.
#[must_use]
pub fn image_size(
    content_bytes: u64,
    entries: u64,
    read_only: bool,
    quota_mb: Option<u64>,
) -> ImageSize {
    if read_only {
        return ImageSize {
            bytes: crate::rootfs::image_size(content_bytes),
            inodes: crate::rootfs::inode_count(entries),
        };
    }
    let bytes = (2 * content_bytes)
        .max(content_bytes + GIB)
        .max(quota_mb.unwrap_or(0) * MIB)
        .div_ceil(64 * MIB)
        * (64 * MIB);
    ImageSize {
        bytes,
        inodes: (bytes / (16 * 1024)).max(2 * entries + 4096),
    }
}

/// Options of one workspace image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageOpts<'a> {
    /// ext4 label (the guest's drive lookup fallback).
    pub label: &'a str,
    /// Owner of the image root and every entry (the guest user).
    pub owner: (u32, u32),
    /// Read-only image: no journal, no free-space headroom.
    pub read_only: bool,
    pub quota_mb: Option<u64>,
}

/// Build `img` from host dir `root`, using `work_dir` (which must contain `img`) for the
/// intermediate tar.
pub fn build_image(
    strategy: MkfsStrategy,
    root: &Path,
    work_dir: &Path,
    img: &Path,
    opts: &ImageOpts<'_>,
) -> Result<PackStats> {
    let ImageOpts {
        label,
        owner,
        read_only,
        quota_mb,
    } = *opts;
    let stem = img
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tar_path = work_dir.join(format!("{stem}.tar"));
    let res = (|| {
        let stats = {
            let f = File::create(&tar_path).map_err(|e| io_at(&tar_path, e))?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            let stats = pack_dir(root, owner, &mut w).map_err(|e| io_at(root, e))?;
            w.into_inner()
                .map_err(|e| io_at(&tar_path, e.into_error()))?
                .sync_data()
                .map_err(|e| io_at(&tar_path, e))?;
            stats
        };
        let content = fs::metadata(&tar_path)
            .map_err(|e| io_at(&tar_path, e))?
            .len();
        let size = image_size(content, stats.entries(), read_only, quota_mb);
        let params = MkfsParams {
            label: label.to_owned(),
            uuid: uuid::Uuid::new_v4().to_string(),
            size_bytes: size.bytes,
            inodes: size.inodes,
            journal: !read_only,
            root_owner: Some(owner),
        };
        mkfs::mkfs_from_tar(strategy, work_dir, &tar_path, img, &params).map_err(|e| {
            let _ = fs::remove_file(img);
            SandboxError::Workspace(format!(
                "building workspace image from {}: {e}",
                root.display()
            ))
        })?;
        Ok(stats)
    })();
    let _ = fs::remove_file(&tar_path);
    res
}

/// Shared read-only image for (`workspace_id`, `generation`, tree fingerprint, `owner`)
/// under `cache_dir/<workspace_id>/`. Builds it on a miss (temp dir + atomic rename) and
/// prunes images of older keys. Returns `(image, cache_hit)`.
pub fn cached_ro_image(
    strategy: MkfsStrategy,
    cache_dir: &Path,
    workspace_id: &str,
    generation: u64,
    root: &Path,
    owner: (u32, u32),
    label: &str,
) -> Result<(PathBuf, bool)> {
    let dir = cache_dir.join(workspace_id);
    create_private_dir_all(&dir)?;
    let fp = fingerprint(root).map_err(|e| io_at(root, e))?;
    let name = format!("ro-{generation}-{fp}-{}-{}-{label}.ext4", owner.0, owner.1);
    let img = dir.join(&name);
    if img.is_file() {
        return Ok((img, true));
    }
    let tmp = mkfs::tempdir_in(&dir, "build").map_err(|e| backend(format!("{e}")))?;
    let tmp_img = tmp.join(&name);
    let opts = ImageOpts {
        label,
        owner,
        read_only: true,
        quota_mb: None,
    };
    let res = build_image(strategy, root, &tmp, &tmp_img, &opts).and_then(|_| {
        fs::set_permissions(&tmp_img, fs::Permissions::from_mode(0o444))
            .and_then(|()| fs::rename(&tmp_img, &img))
            .map_err(|e| io_at(&img, e))
    });
    let _ = fs::remove_dir_all(&tmp);
    res?;
    // Prune older keys; sandboxes still running keep their open file (unlink is safe).
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let n = e.file_name();
            let n = n.to_string_lossy();
            if n.starts_with("ro-") && n.ends_with(".ext4") && *n != *name {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    Ok((img, false))
}

/// Per-sandbox scratch drive: sparse copy of a cached pre-formatted blank image
/// (`cache/blank/<mib>-v<format>.ext4`, created once). Falls back to formatting in place.
pub fn scratch_drive(cache_root: &Path, size_mib: u64, dest: &Path) -> Result<()> {
    let blank_dir = cache_root.join("blank");
    let blank = blank_dir.join(format!(
        "{size_mib}-v{}.ext4",
        crate::rootfs::SCRATCH_FORMAT_VERSION
    ));
    if !blank.is_file() {
        create_private_dir_all(&blank_dir)?;
        let tmp = blank_dir.join(format!(".{size_mib}.ext4.{}.part", std::process::id()));
        crate::rootfs::create_scratch(&tmp, size_mib).map_err(|e| backend(format!("{e}")))?;
        fs::rename(&tmp, &blank).map_err(|e| io_at(&blank, e))?;
    }
    match sparse_copy(&blank, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::debug!(error = %e, "sparse copy failed; formatting scratch in place");
            let _ = fs::remove_file(dest);
            crate::rootfs::create_scratch(dest, size_mib)
                .map(drop)
                .map_err(|e| backend(format!("{e}")))
        }
    }
}

/// Copy only the data extents of `src` (`SEEK_DATA`/`SEEK_HOLE`), keeping holes.
#[cfg(target_os = "linux")]
pub fn sparse_copy(src: &Path, dest: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    use rustix::fs::{SeekFrom, seek};

    let input = File::open(src)?;
    let len = input.metadata()?.len();
    let out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    out.set_len(len)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0u64;
    while pos < len {
        let data = match seek(&input, SeekFrom::Data(pos)) {
            Ok(d) => d,
            Err(rustix::io::Errno::NXIO) => break, // only a hole remains
            Err(e) => return Err(e.into()),
        };
        let hole = seek(&input, SeekFrom::Hole(data))?.min(len);
        let mut off = data;
        while off < hole {
            let want = usize::try_from((hole - off).min(buf.len() as u64)).unwrap_or(buf.len());
            let n = input.read_at(&mut buf[..want], off)?;
            if n == 0 {
                break;
            }
            out.write_all_at(&buf[..n], off)?;
            off += n as u64;
        }
        pos = hole;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn sparse_copy(src: &Path, dest: &Path) -> io::Result<()> {
    fs::copy(src, dest).map(drop)
}

/// Read a guest export (raw tar until EOF) from `r` into the fresh, empty `staging` dir.
pub fn receive_export<R: Read>(r: R, staging: &Path, limits: &UnpackLimits) -> Result<UnpackStats> {
    unpack_safe(r, staging, limits)
}

pub(crate) fn create_private_dir_all(p: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .map_err(|e| io_at(p, e))
}

/// Default idle timeout while reading an export stream.
pub const EXPORT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default fixed part of the overall export deadline.
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(120);
/// Default throughput the overall export deadline assumes on top of [`EXPORT_TIMEOUT`]
/// (a full 10 GiB drive gets 120 s + 320 s).
pub const EXPORT_MIN_BYTES_PER_SEC: u64 = 32 * MIB;

/// Overall deadline for exporting a drive of `capacity` bytes: `base + capacity / rate`.
#[must_use]
pub fn export_deadline(base: Duration, capacity: u64, min_bytes_per_sec: u64) -> Duration {
    base.saturating_add(Duration::from_secs(capacity / min_bytes_per_sec.max(1)))
}

/// Blocking export-stream reader with an idle timeout **and** an overall deadline: each read
/// waits at most `min(idle, time left)`, and once the deadline passes every read fails with
/// `TimedOut`, so a guest dripping one byte at a time cannot stall teardown.
#[derive(Debug)]
pub struct DeadlineReader {
    inner: std::os::unix::net::UnixStream,
    idle: Duration,
    deadline: std::time::Instant,
}

impl DeadlineReader {
    pub fn new(
        inner: std::os::unix::net::UnixStream,
        idle: Duration,
        deadline: std::time::Instant,
    ) -> Self {
        Self {
            inner,
            idle,
            deadline,
        }
    }

    fn expired() -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "workspace export exceeded its overall deadline",
        )
    }
}

impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(Self::expired());
        }
        // `set_read_timeout(Some(0))` is an error; `left` is non-zero here.
        self.inner.set_read_timeout(Some(left.min(self.idle)))?;
        match self.inner.read(buf) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if std::time::Instant::now() >= self.deadline {
                    Err(Self::expired())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("workspace export idle for {:?}", self.idle),
                    ))
                }
            }
            r => r,
        }
    }
}

pub(crate) fn io_at(path: &Path, e: io::Error) -> SandboxError {
    SandboxError::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn backend(message: String) -> SandboxError {
    SandboxError::Backend {
        backend: "firecracker".into(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::process::Command;

    use super::*;

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join("README.md"), "hello\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("src/nested/run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(
            root.join("src/nested/run.sh"),
            fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        symlink("/etc/passwd", root.join("escape")).unwrap();
        std::os::unix::net::UnixListener::bind(root.join("sock")).unwrap();
    }

    #[test]
    fn pack_dir_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        tree(&root);
        let mut buf = Vec::new();
        let stats = pack_dir(&root, (1000, 1001), &mut buf).unwrap();
        assert_eq!(
            (stats.dirs, stats.files, stats.symlinks, stats.skipped),
            (2, 3, 1, 1)
        );
        let mut ar = tar::Archive::new(&buf[..]);
        let mut seen = Vec::new();
        for e in ar.entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (1000, 1001));
            let p = e.path().unwrap().into_owned();
            if p == Path::new("src/nested/run.sh") {
                assert_eq!(h.mode().unwrap(), 0o755, "setuid dropped");
            }
            if p == Path::new("escape") {
                assert_eq!(e.link_name().unwrap().unwrap(), Path::new("/etc/passwd"));
            }
            seen.push(p.display().to_string());
        }
        assert_eq!(
            seen,
            [
                "README.md",
                "escape",
                "src",
                "src/main.rs",
                "src/nested",
                "src/nested/run.sh"
            ]
        );
        // Round-trips through the host's hostile-archive unpacker.
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).unwrap();
        receive_export(&buf[..], &staging, &UnpackLimits::default()).unwrap();
        assert_eq!(
            fs::read_to_string(staging.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert!(pack_dir(&root.join("README.md"), (0, 0), Vec::new()).is_err());
    }

    #[test]
    fn fingerprint_tracks_changes() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let a = fingerprint(dir.path()).unwrap();
        assert_eq!(a, fingerprint(dir.path()).unwrap());
        fs::write(dir.path().join("src/new.txt"), "x").unwrap();
        assert_ne!(a, fingerprint(dir.path()).unwrap());
    }

    #[test]
    fn deadline_reader_aborts_a_slow_drip() {
        use std::io::Write as _;
        let (mut tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        let dripper = std::thread::spawn(move || {
            // One byte every 20 ms, far longer than the deadline.
            for _ in 0..200 {
                if tx.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let t0 = std::time::Instant::now();
        let deadline = t0 + Duration::from_millis(300);
        let mut r = DeadlineReader::new(rx, Duration::from_secs(5), deadline);
        let mut sink = Vec::new();
        let err = r.read_to_end(&mut sink).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("overall deadline"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(!sink.is_empty(), "idle timeout never fired");
        drop(r);
        dripper.join().unwrap();
    }

    #[test]
    fn deadline_reader_idle_timeout() {
        let (_tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut r = DeadlineReader::new(rx, Duration::from_millis(50), deadline);
        let err = r.read(&mut [0u8; 8]).unwrap_err();
        assert!(err.to_string().contains("idle"), "{err}");
    }

    #[test]
    fn export_deadline_scales_with_capacity() {
        assert_eq!(
            export_deadline(EXPORT_TIMEOUT, 10 * GIB, EXPORT_MIN_BYTES_PER_SEC),
            Duration::from_secs(120 + 320)
        );
        assert_eq!(
            export_deadline(Duration::from_secs(1), 1, 0),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn size_policy() {
        let rw = image_size(10 * MIB, 100, false, None);
        assert_eq!(rw.bytes, 10 * MIB + GIB + 54 * MIB); // 1034 MiB → 1088 MiB (64-aligned)
        assert_eq!(rw.inodes, rw.bytes / 16384);
        let big = image_size(3 * GIB, 10, false, None);
        assert_eq!(big.bytes, 6 * GIB);
        let quota = image_size(0, 0, false, Some(4096));
        assert_eq!(quota.bytes, 4 * GIB);
        let many = image_size(0, 1_000_000, false, None);
        assert_eq!(many.inodes, 2_004_096);
        let ro = image_size(100 * MIB, 10, true, None);
        assert_eq!(ro.bytes, 192 * MIB);
    }

    fn debugfs(img: &Path, cmd: &str) -> String {
        let out = Command::new("debugfs")
            .args(["-R", cmd])
            .arg(img)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn have(tool: &str) -> bool {
        Command::new(tool).arg("-V").output().is_ok()
    }

    /// Builds real ext4 images and inspects them with debugfs (skipped without e2fsprogs).
    #[test]
    fn image_build_and_ro_cache() {
        if !have("mke2fs") || !have("debugfs") {
            eprintln!("e2fsprogs not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let Ok(strategy) = mkfs::detect(dir.path()) else {
            eprintln!("no mkfs strategy; skipping");
            return;
        };
        let root = dir.path().join("ws");
        tree(&root);
        let img = dir.path().join("ws-0.ext4");
        let opts = ImageOpts {
            label: "ws0",
            owner: (1000, 1000),
            read_only: false,
            quota_mb: None,
        };
        let stats = build_image(strategy, &root, dir.path(), &img, &opts).unwrap();
        assert_eq!(stats.files, 3);
        assert!(!dir.path().join("ws-0.ext4.tar").exists(), "tar removed");
        let md = fs::metadata(&img).unwrap();
        assert_eq!(md.len() % (64 * MIB), 0);
        assert!(md.blocks() * 512 < md.len() / 4, "image is sparse");
        assert_eq!(debugfs(&img, "cat /src/main.rs"), "fn main() {}\n");
        let stat_root = debugfs(&img, "stat /");
        assert!(stat_root.contains("User:  1000"), "{stat_root}");
        let stat = debugfs(&img, "stat /escape");
        assert!(stat.contains("Type: symlink"), "{stat}");
        assert!(
            debugfs(&img, "stats").contains("has_journal"),
            "rw image journaled"
        );

        let cache = dir.path().join("ro");
        let (a, hit) =
            cached_ro_image(strategy, &cache, "wsid", 3, &root, (1000, 1000), "ws1").unwrap();
        assert!(!hit);
        assert!(!debugfs(&a, "stats").contains("has_journal"));
        let (b, hit) =
            cached_ro_image(strategy, &cache, "wsid", 3, &root, (1000, 1000), "ws1").unwrap();
        assert!(hit && a == b);
        let (c, hit) =
            cached_ro_image(strategy, &cache, "wsid", 4, &root, (1000, 1000), "ws1").unwrap();
        assert!(!hit && c != a);
        assert!(!a.exists(), "older generation pruned");

        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let img = dir.path().join("empty.ext4");
        let opts = ImageOpts {
            label: "ws2",
            owner: (0, 0),
            ..opts
        };
        build_image(strategy, &empty, dir.path(), &img, &opts).unwrap();
        assert!(debugfs(&img, "ls -l /").contains("lost+found"));
    }

    #[test]
    fn scratch_from_blank_is_sparse() {
        if !have("mke2fs") {
            eprintln!("mke2fs not installed; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("scratch.ext4");
        scratch_drive(dir.path(), 512, &dest).unwrap();
        assert!(dir.path().join("blank/512-v2.ext4").is_file());
        let md = fs::metadata(&dest).unwrap();
        assert_eq!(md.len(), 512 * MIB);
        assert!(md.blocks() * 512 < 64 * MIB);
        let a = fs::read(dir.path().join("blank/512-v2.ext4")).unwrap();
        assert!(a == fs::read(&dest).unwrap(), "copy is byte-identical");
        let dest2 = dir.path().join("scratch2.ext4");
        scratch_drive(dir.path(), 512, &dest2).unwrap();
    }
}
