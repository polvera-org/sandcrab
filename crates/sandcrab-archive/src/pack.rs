//! The one packer: write a tree as a `sandcrab-tar-v1` archive (see
//! [`sandcrab_protocol::init::archive`]). The guest uses it to send a workspace back, the
//! host to send one in (or to fill a workspace drive).
//!
//! - Symlinks are stored, never followed; a file is opened with `O_NOFOLLOW`, so a symlink
//!   swapped in after the `lstat` is not read through.
//! - The walk stays on the root's filesystem (nested mounts are skipped).
//! - Sockets, FIFOs and devices are skipped; hard links are stored as independent files.
//! - Setuid, setgid and file sticky bits are dropped.
//! - Paths an [`IgnoreSet`] matches are skipped, a directory with everything in it.
//!
//! [`scan_tree`] is the stat-only twin of [`pack_tree`]: same walk, same filters, no file
//! content read. Senders run it first and refuse a tree over the limit before the first byte
//! ([`check_fits`], [`check_limits`]).

use std::{
    fs::{self, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use sandcrab_protocol::init::archive::{DIR_PERMISSION_MASK, PERMISSION_MASK, SKIPPED_ROOT_ENTRY};

use crate::{Error, IgnoreSet, UnpackLimits};

/// How [`pack_tree_with`] and [`scan_tree_with`] walk a tree.
#[derive(Debug, Clone, Default)]
pub struct PackOptions {
    /// Recorded uid and gid of every entry; `None` keeps each entry's own.
    pub owner: Option<(u32, u32)>,
    /// Paths (relative to the root) left out.
    pub ignore: IgnoreSet,
    /// Keep `lost+found` at the root. By default it is skipped: `mke2fs` creates it on a
    /// workspace drive and it is not workspace content.
    pub include_root_lost_found: bool,
}

/// What [`pack_tree`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackStats {
    pub dirs: u64,
    pub files: u64,
    pub symlinks: u64,
    /// File content bytes (excluding headers / padding).
    pub bytes: u64,
    /// Sockets, FIFOs and device nodes that were skipped.
    pub skipped_special: u64,
    /// Entries on another filesystem (nested mounts) that were skipped.
    pub skipped_other_fs: u64,
    /// Entries an ignore pattern matched (a directory counts once, its contents not at all).
    pub skipped_ignored: u64,
}

impl PackStats {
    /// Directories + files + symlinks.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.dirs + self.files + self.symlinks
    }
}

/// Pack the tree under `root` into `w` (see the format rules in
/// [`sandcrab_protocol::init::archive`]). `owner` overrides the recorded uid/gid.
///
/// Entries that vanish while packing are skipped; a file that shrinks is zero-padded and one
/// that grows is truncated to its size at `stat` time, so the archive always stays well-formed.
pub fn pack_tree<W: Write>(root: &Path, owner: Option<(u32, u32)>, w: W) -> io::Result<PackStats> {
    pack_tree_with(
        root,
        &PackOptions {
            owner,
            ..PackOptions::default()
        },
        w,
    )
}

/// [`pack_tree`] with ignore rules and the other [`PackOptions`].
pub fn pack_tree_with<W: Write>(root: &Path, opts: &PackOptions, w: W) -> io::Result<PackStats> {
    let root_md = fs::symlink_metadata(root)?;
    if !root_md.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", root.display()),
        ));
    }
    let root_dev = root_md.dev();
    let mut stats = PackStats::default();
    let mut builder = tar::Builder::new(w);
    // Stack of (relative path, absolute path); children pushed in reverse byte order so they
    // pop in order, giving a deterministic pre-order walk.
    let mut stack: Vec<(PathBuf, PathBuf)> = Vec::new();
    push_children(root, Path::new(""), true, opts, &mut stack)?;

    while let Some((rel, abs)) = stack.pop() {
        let md = match fs::symlink_metadata(&abs) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let ft = md.file_type();
        if md.dev() != root_dev {
            stats.skipped_other_fs += 1;
            continue;
        }
        if opts.ignore.matches(&rel, ft.is_dir()) {
            stats.skipped_ignored += 1;
            continue;
        }
        let mut header = base_header(&md, opts.owner);
        if ft.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(md.mode() & DIR_PERMISSION_MASK);
            header.set_size(0);
            builder.append_data(&mut header, &rel, io::empty())?;
            stats.dirs += 1;
            match push_children(&abs, &rel, false, opts, &mut stack) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        } else if ft.is_symlink() {
            let target = match fs::read_link(&abs) {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_mode(PERMISSION_MASK);
            header.set_size(0);
            builder.append_link(&mut header, &rel, &target)?;
            stats.symlinks += 1;
        } else if ft.is_file() {
            // O_NOFOLLOW: never read through a symlink swapped in after the lstat.
            let file = match fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&abs)
            {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("cannot open `{}` for packing: {e}", rel.display()),
                    ));
                }
            };
            let size = md.len();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(md.mode() & PERMISSION_MASK);
            header.set_size(size);
            builder.append_data(&mut header, &rel, ExactSize::new(file, size))?;
            stats.files += 1;
            stats.bytes += size;
        } else {
            stats.skipped_special += 1;
        }
    }
    let mut w = builder.into_inner()?;
    w.flush()?;
    Ok(stats)
}

/// What a [`scan_tree`] walk saw (same filters as [`pack_tree`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeScan {
    /// Directories + files + symlinks.
    pub entries: u64,
    /// Sum of regular-file apparent sizes (what the archive will carry).
    pub apparent_bytes: u64,
    /// Sum of regular-file allocated sizes.
    pub allocated_bytes: u64,
    /// The file whose apparent size exceeds its allocation the most:
    /// (relative path, apparent, allocated).
    pub most_sparse: Option<(PathBuf, u64, u64)>,
    /// The file with the largest apparent size: (relative path, apparent).
    pub largest_file: Option<(PathBuf, u64)>,
}

/// Stat-only walk of `root` (no file contents read).
pub fn scan_tree(root: &Path) -> io::Result<TreeScan> {
    scan_tree_with(root, &PackOptions::default())
}

/// [`scan_tree`] with the [`PackOptions`] the pack will use (`owner` does not matter here).
pub fn scan_tree_with(root: &Path, opts: &PackOptions) -> io::Result<TreeScan> {
    let root_dev = fs::symlink_metadata(root)?.dev();
    let mut scan = TreeScan::default();
    let mut stack: Vec<(PathBuf, PathBuf)> = Vec::new();
    push_children(root, Path::new(""), true, opts, &mut stack)?;
    while let Some((rel, abs)) = stack.pop() {
        let md = match fs::symlink_metadata(&abs) {
            Ok(md) => md,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let ft = md.file_type();
        if md.dev() != root_dev || !(ft.is_dir() || ft.is_file() || ft.is_symlink()) {
            continue;
        }
        if opts.ignore.matches(&rel, ft.is_dir()) {
            continue;
        }
        scan.entries += 1;
        if ft.is_dir() {
            match push_children(&abs, &rel, false, opts, &mut stack) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        } else if ft.is_file() {
            let (size, alloc) = (md.len(), md.blocks().saturating_mul(512));
            scan.apparent_bytes = scan.apparent_bytes.saturating_add(size);
            scan.allocated_bytes = scan.allocated_bytes.saturating_add(alloc);
            if scan.largest_file.as_ref().is_none_or(|(_, s)| size > *s) {
                scan.largest_file = Some((rel.clone(), size));
            }
            let gap = size.saturating_sub(alloc);
            if gap > 0
                && scan
                    .most_sparse
                    .as_ref()
                    .is_none_or(|(_, s, a)| gap > s.saturating_sub(*a))
            {
                scan.most_sparse = Some((rel, size, alloc));
            }
        }
    }
    Ok(scan)
}

/// Refuse an export whose archive content would exceed `capacity` bytes.
pub fn check_fits(scan: &TreeScan, capacity: u64) -> io::Result<()> {
    if scan.apparent_bytes <= capacity {
        return Ok(());
    }
    let hint = match &scan.most_sparse {
        Some((p, size, alloc)) => format!(
            "; sparse file `{}` alone is {size} bytes apparent / {alloc} allocated",
            p.display()
        ),
        None => String::new(),
    };
    Err(io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!(
            "workspace export would carry {} bytes of file content but the drive holds {capacity} \
             (sparse files and hard links are exported at their full apparent size){hint}; \
             shrink or delete them before the sandbox is destroyed",
            scan.apparent_bytes
        ),
    ))
}

/// Refuse, before anything is sent, a tree the receiver would reject: more entries, more
/// content bytes, or a larger file than `limits` allows. The receiver checks again.
pub fn check_limits(scan: &TreeScan, limits: &UnpackLimits) -> crate::Result<()> {
    if scan.entries > limits.max_entries {
        return Err(Error::LimitExceeded(format!(
            "the tree has {} entries (limit {})",
            scan.entries, limits.max_entries
        )));
    }
    let file_cap = limits.max_file_bytes.min(limits.max_total_bytes);
    if let Some((p, size)) = &scan.largest_file
        && *size > file_cap
    {
        return Err(Error::LimitExceeded(format!(
            "`{}` is {size} bytes (limit {file_cap} for one file; a sparse file counts at its \
             full apparent size)",
            p.display()
        )));
    }
    if scan.apparent_bytes > limits.max_total_bytes {
        return Err(Error::LimitExceeded(format!(
            "the tree holds {} bytes of file content (limit {}; sparse files and hard links \
             count at their full apparent size)",
            scan.apparent_bytes, limits.max_total_bytes
        )));
    }
    Ok(())
}

fn push_children(
    dir: &Path,
    rel: &Path,
    is_root: bool,
    opts: &PackOptions,
    stack: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    let skip_lost_found = is_root && !opts.include_root_lost_found;
    // A directory that cannot be listed completely fails the pack: an archive that silently
    // misses entries would delete them on the receiving side.
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if !(skip_lost_found && name == SKIPPED_ROOT_ENTRY) {
            names.push(name);
        }
    }
    names.sort_by(|a, b| a.as_encoded_bytes().cmp(b.as_encoded_bytes()));
    for name in names.into_iter().rev() {
        stack.push((rel.join(&name), dir.join(&name)));
    }
    Ok(())
}

fn base_header(md: &Metadata, owner: Option<(u32, u32)>) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    let (uid, gid) = owner.unwrap_or((md.uid(), md.gid()));
    h.set_uid(u64::from(uid));
    h.set_gid(u64::from(gid));
    h.set_mtime(u64::try_from(md.mtime()).unwrap_or(0));
    h
}

/// Reader that yields exactly `size` bytes: truncates growth, zero-pads shrinkage.
struct ExactSize<R> {
    inner: io::Take<R>,
    remaining: u64,
}

impl<R: Read> ExactSize<R> {
    fn new(inner: R, size: u64) -> Self {
        Self {
            inner: inner.take(size),
            remaining: size,
        }
    }
}

impl<R: Read> Read for ExactSize<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let n = match self.inner.read(buf)? {
            0 => {
                let n = usize::try_from(self.remaining)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                buf[..n].fill(0);
                n
            }
            n => n,
        };
        self.remaining -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn exact_size_pads_and_truncates() {
        let mut out = Vec::new();
        ExactSize::new(&b"abc"[..], 5)
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, b"abc\0\0");
        out.clear();
        ExactSize::new(&b"abcdef"[..], 2)
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, b"ab");
    }

    fn names(archive: &[u8]) -> Vec<String> {
        tar::Archive::new(archive)
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        fs::create_dir_all(r.join("src/node_modules/dep")).unwrap();
        fs::create_dir_all(r.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(r.join("lost+found")).unwrap();
        fs::create_dir_all(r.join("src/lost+found")).unwrap();
        fs::write(r.join("node_modules/pkg/index.js"), b"x").unwrap();
        fs::write(r.join("src/node_modules/dep/a.js"), b"y").unwrap();
        fs::write(r.join("src/main.rs"), b"fn main() {}").unwrap();
        fs::write(r.join("src/debug.log"), b"log").unwrap();
        fs::write(r.join("top.log"), b"log").unwrap();
        // A file named like an ignored directory is not a directory.
        fs::write(r.join("src/target"), b"file").unwrap();
        symlink("node_modules", r.join("nm-link")).unwrap();
        t
    }

    #[test]
    fn default_options_ignore_nothing_but_root_lost_found() {
        let t = tree();
        let mut a = Vec::new();
        let stats = pack_tree(t.path(), None, &mut a).unwrap();
        assert_eq!(
            names(&a),
            [
                "nm-link",
                "node_modules",
                "node_modules/pkg",
                "node_modules/pkg/index.js",
                "src",
                "src/debug.log",
                "src/lost+found",
                "src/main.rs",
                "src/node_modules",
                "src/node_modules/dep",
                "src/node_modules/dep/a.js",
                "src/target",
                "top.log",
            ]
        );
        assert_eq!(stats.skipped_ignored, 0);
        assert_eq!(stats.entries(), 13);
        assert_eq!(scan_tree(t.path()).unwrap().entries, 13);

        let opts = PackOptions {
            include_root_lost_found: true,
            ..PackOptions::default()
        };
        let mut b = Vec::new();
        pack_tree_with(t.path(), &opts, &mut b).unwrap();
        assert!(names(&b).contains(&"lost+found".to_owned()));
        assert_eq!(scan_tree_with(t.path(), &opts).unwrap().entries, 14);
    }

    #[test]
    fn ignored_paths_are_not_packed_or_counted() {
        let t = tree();
        let opts = PackOptions {
            ignore: IgnoreSet::new(["node_modules/", "**/*.log", "**/target/"]).unwrap(),
            ..PackOptions::default()
        };
        let mut a = Vec::new();
        let stats = pack_tree_with(t.path(), &opts, &mut a).unwrap();
        assert_eq!(
            names(&a),
            [
                // The symlink is not a directory, so `node_modules/` does not cover its name
                // (and `nm-link` is another name anyway); it is stored, never followed.
                "nm-link",
                "src",
                "src/lost+found",
                "src/main.rs",
                // `node_modules/` is anchored at the root.
                "src/node_modules",
                "src/node_modules/dep",
                "src/node_modules/dep/a.js",
                // A file: `**/target/` is directories only.
                "src/target",
            ]
        );
        // The root `node_modules` counts once, plus the two logs.
        assert_eq!(stats.skipped_ignored, 3);
        let scan = scan_tree_with(t.path(), &opts).unwrap();
        assert_eq!(scan.entries, stats.entries());
        assert_eq!(scan.apparent_bytes, stats.bytes);

        let deep = PackOptions {
            ignore: IgnoreSet::new(["**/node_modules/"]).unwrap(),
            ..PackOptions::default()
        };
        let mut b = Vec::new();
        pack_tree_with(t.path(), &deep, &mut b).unwrap();
        assert!(!names(&b).iter().any(|n| n.contains("node_modules")));
    }

    #[test]
    fn an_ignored_directory_is_never_entered() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("secret")).unwrap();
        fs::write(t.path().join("secret/key"), b"k").unwrap();
        fs::write(t.path().join("ok"), b"1").unwrap();
        // Unreadable: a walk that entered it would fail.
        fs::set_permissions(t.path().join("secret"), fs::Permissions::from_mode(0o000)).unwrap();
        let opts = PackOptions {
            ignore: IgnoreSet::new(["secret/"]).unwrap(),
            ..PackOptions::default()
        };
        let mut a = Vec::new();
        let packed = pack_tree_with(t.path(), &opts, &mut a);
        let scanned = scan_tree_with(t.path(), &opts);
        fs::set_permissions(t.path().join("secret"), fs::Permissions::from_mode(0o755)).unwrap();
        packed.unwrap();
        assert_eq!(names(&a), ["ok"]);
        assert_eq!(scanned.unwrap().entries, 1);
    }

    #[test]
    fn symlinks_are_stored_not_followed_and_owner_is_applied() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"host secret").unwrap();
        let t = tempfile::tempdir().unwrap();
        symlink(outside.path(), t.path().join("dir-link")).unwrap();
        symlink(outside.path().join("secret"), t.path().join("file-link")).unwrap();
        fs::write(t.path().join("run.sh"), b"#!").unwrap();
        fs::set_permissions(t.path().join("run.sh"), fs::Permissions::from_mode(0o6755)).unwrap();
        let mut a = Vec::new();
        let stats = pack_tree(t.path(), Some((1000, 1001)), &mut a).unwrap();
        assert_eq!((stats.symlinks, stats.files, stats.dirs), (2, 1, 0));
        assert!(!a.windows(11).any(|w| w == b"host secret"));
        for e in tar::Archive::new(&a[..]).entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (1000, 1001));
            assert_eq!(h.mode().unwrap() & 0o7000, 0, "setuid/setgid dropped");
            if e.path().unwrap().ends_with("run.sh") {
                assert_eq!(h.entry_type(), tar::EntryType::Regular);
            } else {
                assert_eq!(h.entry_type(), tar::EntryType::Symlink);
            }
        }
    }

    #[test]
    fn check_limits_names_the_limit() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("small"), vec![1u8; 10]).unwrap();
        fs::write(t.path().join("big"), vec![1u8; 100]).unwrap();
        let scan = scan_tree(t.path()).unwrap();
        assert_eq!(
            scan.largest_file,
            Some((PathBuf::from("big"), 100)),
            "{scan:?}"
        );
        check_limits(&scan, &UnpackLimits::default()).unwrap();
        let err = |limits: UnpackLimits| check_limits(&scan, &limits).unwrap_err().to_string();
        let e = err(UnpackLimits {
            max_entries: 1,
            ..UnpackLimits::default()
        });
        assert!(e.contains("2 entries (limit 1)"), "{e}");
        let e = err(UnpackLimits {
            max_file_bytes: 99,
            ..UnpackLimits::default()
        });
        assert!(e.contains("`big` is 100 bytes (limit 99"), "{e}");
        let e = err(UnpackLimits {
            max_total_bytes: 109,
            max_file_bytes: 100,
            ..UnpackLimits::default()
        });
        assert!(e.contains("110 bytes of file content (limit 109"), "{e}");
        check_limits(
            &scan,
            &UnpackLimits {
                max_entries: 2,
                max_total_bytes: 110,
                max_file_bytes: 100,
                ..UnpackLimits::default()
            },
        )
        .unwrap();
        // An ignored file does not count.
        let opts = PackOptions {
            ignore: IgnoreSet::new(["big"]).unwrap(),
            ..PackOptions::default()
        };
        let scan = scan_tree_with(t.path(), &opts).unwrap();
        assert_eq!((scan.entries, scan.apparent_bytes), (1, 10));
    }
}
