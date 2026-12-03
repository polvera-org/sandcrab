//! The host half of a copy back: where a tree from a guest is staged, how it becomes the
//! content of the host directory, and how a host tree is fingerprinted.
//!
//! A tree from a guest is first unpacked into a fresh **staging** directory
//! ([`staging_dir`], [`fresh_staging`]) and only then committed ([`commit_ignoring`]), so a
//! copy that fails never touches the host directory:
//!
//! - a `ManagedDir` without ignore patterns is swapped in atomically;
//! - a `HostDir`, an ad-hoc host mount, and any tree with ignore patterns is mirrored in
//!   place ([`mirror_apply_ignoring`]). That is not atomic: a crash mid-apply leaves a mix.
//!
//! # What the mirror never does
//!
//! Everything in staging was written by the sandbox user (whoever answers on the sandbox port
//! is the guest), so the mirror is where a hostile tree meets the host directory:
//!
//! - **Ignored paths stay as they are**, under every spelling the host filesystem treats as
//!   the same name. Patterns match by bytes; a filesystem that folds case or normalises
//!   Unicode (APFS by default) does not. So a staged name that resolves to an existing host
//!   entry with a different spelling fails the mirror (`.GIT` against the host's `.git`, an
//!   NFD name against an NFC one), and on a host whose filesystems usually fold case
//!   (macOS) so does a staged name that matches an ignore pattern only when case is ignored.
//! - **Git's control files stay as they are** when the caller asks for it
//!   ([`commit_guarded`], which core's sync does by default): see [`is_git_control_path`].
//!
//! The walk is by path: `lstat` before every step, never through a symlink that is there at
//! that moment, but a host process that swaps a directory for a symlink between the check
//! and the use is not excluded (review H1, L4). The host tree belongs to the user the server
//! runs as, so that is a race against oneself; the server refuses synced mounts for any
//! other user.
//!
//! Everything here is blocking; call it from `spawn_blocking`. It serves both core's sync
//! through `crabd` and the Firecracker backend's drive-based copy.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sandcrab_archive::IgnoreSet;
use sandcrab_protocol::init::archive::{DIR_PERMISSION_MASK, PERMISSION_MASK};

use crate::{Result, SandboxError, WorkspaceBacking};

/// Cheap change detector for a tree: entry count, total size, newest mtime and ctime.
/// Catches out-of-band edits of a host directory; it reads no file content, so an edit that
/// keeps size and restores both times goes unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TreeFingerprint {
    /// Entries beneath the root.
    pub entries: u64,
    /// Sum of the entries' sizes (`st_size`, directories included).
    pub bytes: u64,
    /// Newest modification time in the tree, the root included (ns since the epoch).
    pub newest_mtime_ns: i128,
    /// Newest status change time in the tree, the root included (ns since the epoch).
    pub newest_ctime_ns: i128,
}

/// `<entries>:<bytes>:<newest mtime>:<newest ctime>`, stable across releases (the Firecracker
/// backend hashes it into a cache key).
impl fmt::Display for TreeFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}:{}",
            self.entries, self.bytes, self.newest_mtime_ns, self.newest_ctime_ns
        )
    }
}

/// [`fingerprint_ignoring`] without ignore patterns.
pub fn fingerprint(root: &Path) -> io::Result<TreeFingerprint> {
    fingerprint_ignoring(root, &IgnoreSet::empty())
}

/// Fingerprint the tree under `root`, leaving out what `ignore` matches (and everything
/// beneath a matched directory): a change to a path that is never synced is no conflict.
/// Never follows a symlink; stays on `root`'s filesystem.
pub fn fingerprint_ignoring(root: &Path, ignore: &IgnoreSet) -> io::Result<TreeFingerprint> {
    let times = |md: &fs::Metadata| {
        (
            i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec()),
            i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
        )
    };
    let mut fp = TreeFingerprint {
        entries: 0,
        bytes: 0,
        newest_mtime_ns: i128::MIN,
        newest_ctime_ns: i128::MIN,
    };
    let dev = fs::symlink_metadata(root)?.dev();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        let (m, c) = times(&fs::symlink_metadata(&dir)?);
        fp.newest_mtime_ns = fp.newest_mtime_ns.max(m);
        fp.newest_ctime_ns = fp.newest_ctime_ns.max(c);
        for e in fs::read_dir(&dir)? {
            let e = e?;
            let md = match fs::symlink_metadata(e.path()) {
                Ok(md) => md,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if md.dev() != dev {
                continue;
            }
            let child_rel = rel.join(e.file_name());
            if !ignore.is_empty() && ignore.matches(&child_rel, md.is_dir()) {
                continue;
            }
            fp.entries += 1;
            fp.bytes += md.len();
            let (m, c) = times(&md);
            fp.newest_mtime_ns = fp.newest_mtime_ns.max(m);
            fp.newest_ctime_ns = fp.newest_ctime_ns.max(c);
            if md.is_dir() {
                stack.push((e.path(), child_rel));
            }
        }
    }
    Ok(fp)
}

/// Where to stage the copy back of a workspace so that [`commit`] is cheap: next to a
/// managed data dir (same filesystem, so the swap is atomic), else under `run_dir`.
#[must_use]
pub fn staging_dir(
    backing: &WorkspaceBacking,
    host_path: &Path,
    run_dir: &Path,
    tag: &str,
) -> PathBuf {
    match backing {
        WorkspaceBacking::ManagedDir(_) => {
            let parent = host_path.parent().unwrap_or(run_dir);
            parent.join(format!(".sc-staging-{tag}"))
        }
        _ => run_dir.join(format!("staging-{tag}")),
    }
}

/// Create an empty private staging dir (removing a stale one first).
pub fn fresh_staging(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        fs::remove_dir_all(path).map_err(|e| SandboxError::io_at(path, e))?;
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|e| SandboxError::io_at(path, e))
}

/// [`commit_ignoring`] without ignore patterns.
pub fn commit(backing: &WorkspaceBacking, staging: &Path, target: &Path) -> Result<()> {
    commit_ignoring(backing, staging, target, &IgnoreSet::empty())
}

/// [`commit_guarded`] without the guard on git's control files.
pub fn commit_ignoring(
    backing: &WorkspaceBacking,
    staging: &Path,
    target: &Path,
    ignore: &IgnoreSet,
) -> Result<()> {
    commit_guarded(backing, staging, target, ignore, false)
}

/// Commit `staging` as the new content of `target`, leaving every host path `ignore`
/// matches as it is. `staging` is gone afterwards.
///
/// - `ManagedDir`, no ignore patterns: swap the directories (`RENAME_EXCHANGE` where
///   available, else two renames), keeping `target`'s mode, then delete the old tree.
/// - `HostDir`, or any backing with ignore patterns: mirror-apply in place (entries absent
///   from staging are deleted; files and symlinks are replaced by rename, or copied across
///   filesystems). Not atomic: a crash mid-apply leaves a mix, which is the documented
///   trade-off for user directories.
///
/// `protect_git`: the mirror also leaves git's control files ([`is_git_control_path`]) as
/// they are on the host, whatever staging holds there. It does not apply to the swap of a
/// managed directory, which is Sandcrab's own storage and is replaced as a whole.
pub fn commit_guarded(
    backing: &WorkspaceBacking,
    staging: &Path,
    target: &Path,
    ignore: &IgnoreSet,
    protect_git: bool,
) -> Result<()> {
    match backing {
        WorkspaceBacking::ManagedDir(_) if ignore.is_empty() => swap_dirs(staging, target),
        WorkspaceBacking::ManagedDir(_) | WorkspaceBacking::HostDir(_) => {
            let mirror = Mirror::new(ignore, protect_git);
            mirror.level(staging, target, Path::new("")).map_err(|e| {
                SandboxError::Workspace(format!(
                    "applying sync-back to {} failed midway: {e}",
                    target.display()
                ))
            })?;
            let kept = mirror.git_kept.get();
            if kept > 0 {
                tracing::warn!(
                    target = %target.display(),
                    entries = kept,
                    "the sandbox changed git control files (hooks, config); the host copies \
                     were kept"
                );
            }
            let _ = fs::remove_dir_all(staging);
            Ok(())
        }
        WorkspaceBacking::BlockVolume(_) => Err(SandboxError::Unimplemented(
            "sync-back of a block volume (its image is the data)",
        )),
    }
}

fn swap_dirs(staging: &Path, target: &Path) -> Result<()> {
    let mode = fs::metadata(target)
        .map_err(|e| SandboxError::io_at(target, e))?
        .mode()
        & 0o7777;
    fs::set_permissions(staging, fs::Permissions::from_mode(mode))
        .map_err(|e| SandboxError::io_at(staging, e))?;
    if exchange(staging, target).is_ok() {
        // `staging` now holds the old tree.
        let _ = fs::remove_dir_all(staging);
        return Ok(());
    }
    let old = target.with_file_name(format!(
        ".sc-old-{}",
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let _ = fs::remove_dir_all(&old);
    fs::rename(target, &old).map_err(|e| SandboxError::io_at(target, e))?;
    if let Err(e) = fs::rename(staging, target) {
        let _ = fs::rename(&old, target);
        return Err(SandboxError::io_at(target, e));
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

#[cfg(target_os = "linux")]
fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn exchange(_a: &Path, _b: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Is `rel` one of the files through which a git repository runs commands or finds the
/// place it reads them from? Beneath any directory named `.git` (letter case ignored):
///
/// - `hooks` (with everything in it), `config`, `config.worktree` and `commondir`;
/// - the same four beneath `modules/<submodule>` at any depth;
/// - the same four directly beneath `worktrees/<name>`.
///
/// A sandbox that could write them on the host would run code there at the user's next
/// `git commit`. This is a narrow guard, not a statement that the rest of a tree written by
/// a sandbox is safe to run.
#[must_use]
pub fn is_git_control_path(rel: &Path) -> bool {
    let names: Vec<&[u8]> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.as_encoded_bytes()),
            _ => None,
        })
        .collect();
    let is = |name: &[u8], what: &str| name.eq_ignore_ascii_case(what.as_bytes());
    let control = |name: &[u8]| {
        ["hooks", "config", "config.worktree", "commondir"]
            .iter()
            .any(|w| is(name, w))
    };
    names.iter().enumerate().any(|(i, name)| {
        if !is(name, ".git") {
            return false;
        }
        match &names[i + 1..] {
            [one] => control(one),
            [first, .., last] if is(first, "modules") => control(last),
            [first, _, last] if is(first, "worktrees") => control(last),
            _ => false,
        }
    })
}

/// Make `target` mirror `staging`. Never follows symlinks in either tree: every lookup is
/// `lstat`, a symlink or file in the way of a directory is removed first, and recursion only
/// enters real directories.
pub fn mirror_apply(staging: &Path, target: &Path) -> io::Result<()> {
    mirror_apply_ignoring(staging, target, &IgnoreSet::empty())
}

/// [`mirror_apply`] that leaves every path `ignore` matches (relative to `target`) exactly
/// as it is on the host: it is not deleted when staging lacks it, and not written when
/// staging has it. So a host `node_modules` that never went into the sandbox survives the
/// way back, and a guest cannot place a file at an ignored path.
///
/// A host directory the guest deleted keeps the ignored paths beneath it (and so stays).
/// A host directory the guest replaced by a file or symlink cannot keep them: that is an
/// error, and the host directory is left in place.
///
/// A staged name that is another spelling of an existing host entry, or (where the host
/// folds case) of an ignored path, is an error: see the module documentation.
pub fn mirror_apply_ignoring(staging: &Path, target: &Path, ignore: &IgnoreSet) -> io::Result<()> {
    Mirror::new(ignore, false).level(staging, target, Path::new(""))
}

/// One mirror apply: what is kept on the host, and how the host names things.
struct Mirror<'a> {
    ignore: &'a IgnoreSet,
    /// Keep [`is_git_control_path`] paths as they are on the host.
    protect_git: bool,
    /// The host's filesystems usually fold case: a staged name that matches an ignore
    /// pattern only when case is ignored is refused.
    fold_case: bool,
    /// `lstat` of a host path. A seam: tests stand in a filesystem that folds names.
    lookup: fn(&Path) -> Option<fs::Metadata>,
    /// Git control entries the sandbox changed and the host kept.
    git_kept: Cell<u64>,
}

impl<'a> Mirror<'a> {
    fn new(ignore: &'a IgnoreSet, protect_git: bool) -> Self {
        Self {
            ignore,
            protect_git,
            fold_case: cfg!(target_os = "macos"),
            lookup: |p| fs::symlink_metadata(p).ok(),
            git_kept: Cell::new(0),
        }
    }

    fn git(&self, rel: &Path) -> bool {
        self.protect_git && is_git_control_path(rel)
    }

    /// The host entry at `rel` is left exactly as it is.
    fn keeps(&self, rel: &Path, is_dir: bool) -> bool {
        self.ignore.matches(rel, is_dir) || self.git(rel)
    }

    fn level(&self, staging: &Path, target: &Path, rel: &Path) -> io::Result<()> {
        let names: BTreeSet<_> = fs::read_dir(staging)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        // 1. Delete what the guest deleted.
        for e in fs::read_dir(target)? {
            let e = e?;
            if !names.contains(&e.file_name()) {
                self.remove_unkept(&e.path(), &rel.join(e.file_name()))?;
            }
        }
        // What the host calls its entries now, byte for byte.
        let host_names: BTreeSet<OsString> = fs::read_dir(target)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        // 2. Add / replace.
        for name in &names {
            let s = staging.join(name);
            let t = target.join(name);
            let child_rel = rel.join(name);
            let smd = fs::symlink_metadata(&s)?;
            if self.git(&child_rel) {
                if differs(&s, &t) {
                    self.git_kept.set(self.git_kept.get() + 1);
                }
                continue;
            }
            if self.ignore.matches(&child_rel, smd.is_dir()) {
                continue;
            }
            if self.fold_case && self.ignore.matches_ignoring_case(&child_rel, smd.is_dir()) {
                return Err(io::Error::other(format!(
                    "`{}` from the sandbox differs only in letter case from an ignored path, \
                     and this host's filesystem treats them as one name",
                    child_rel.display()
                )));
            }
            let tmd = (self.lookup)(&t);
            if let Some(md) = &tmd {
                // The host has an entry there. If it does not list it under this very
                // name, the name is another spelling (case, Unicode normalisation) of an
                // entry that survived step 1, which means one this mirror must keep.
                if !host_names.contains(name) {
                    return Err(io::Error::other(format!(
                        "`{}` from the sandbox is the same entry as `{}` on the host under \
                         this filesystem's rules for names; the host entry is left as it is",
                        child_rel.display(),
                        rel.join(spelling_on_host(target, md).unwrap_or_else(|| "?".into()))
                            .display(),
                    )));
                }
                if self.ignore.matches(&child_rel, md.is_dir()) {
                    continue;
                }
            }
            if smd.is_dir() {
                match tmd {
                    Some(md) if md.is_dir() => {}
                    Some(_) => {
                        fs::remove_file(&t)?;
                        fs::create_dir(&t)?;
                    }
                    None => fs::create_dir(&t)?,
                }
                self.level(&s, &t, &child_rel)?;
                // By path, and it follows a symlink: see the module documentation (L4).
                fs::set_permissions(
                    &t,
                    fs::Permissions::from_mode(smd.mode() & DIR_PERMISSION_MASK),
                )?;
            } else {
                if tmd.is_some_and(|md| md.is_dir()) && !self.remove_unkept(&t, &child_rel)? {
                    return Err(io::Error::other(format!(
                        "`{}` is no longer a directory in the sandbox, but the host directory \
                         holds ignored paths or git control files that are kept",
                        child_rel.display()
                    )));
                }
                match fs::rename(&s, &t) {
                    Ok(()) => {}
                    Err(e) if e.raw_os_error() == Some(18) /* EXDEV */ => copy_entry(&s, &t, &smd)?,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Remove `p` (at `rel` beneath the mirror root) except what this mirror keeps; `false`
    /// when something was kept, and with it every directory above it. Never follows a
    /// symlink.
    fn remove_unkept(&self, p: &Path, rel: &Path) -> io::Result<bool> {
        let md = fs::symlink_metadata(p)?;
        if self.keeps(rel, md.is_dir()) {
            return Ok(false);
        }
        if !md.is_dir() {
            fs::remove_file(p)?;
            return Ok(true);
        }
        if self.ignore.is_empty() && !self.protect_git {
            fs::remove_dir_all(p)?;
            return Ok(true);
        }
        let mut emptied = true;
        for e in fs::read_dir(p)? {
            let e = e?;
            emptied &= self.remove_unkept(&e.path(), &rel.join(e.file_name()))?;
        }
        if emptied {
            fs::remove_dir(p)?;
        }
        Ok(emptied)
    }
}

/// The name under which `dir` lists the entry `md` describes.
fn spelling_on_host(dir: &Path, md: &fs::Metadata) -> Option<OsString> {
    fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let other = fs::symlink_metadata(e.path()).ok()?;
        (other.dev() == md.dev() && other.ino() == md.ino()).then(|| e.file_name())
    })
}

/// Do the trees at `a` and `b` differ in type, content or link target? An unreadable or
/// missing side differs. Only for git control files, which are small.
fn differs(a: &Path, b: &Path) -> bool {
    let (Ok(am), Ok(bm)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return true;
    };
    let (at, bt) = (am.file_type(), bm.file_type());
    if at.is_symlink() || bt.is_symlink() {
        return !(at.is_symlink() && bt.is_symlink())
            || fs::read_link(a).ok() != fs::read_link(b).ok();
    }
    if at.is_dir() || bt.is_dir() {
        let list = |p: &Path| -> Option<BTreeSet<OsString>> {
            fs::read_dir(p)
                .ok()?
                .map(|e| e.map(|e| e.file_name()).ok())
                .collect()
        };
        let (Some(an), Some(bn)) = (list(a), list(b)) else {
            return true;
        };
        return !(at.is_dir() && bt.is_dir())
            || an != bn
            || an.iter().any(|n| differs(&a.join(n), &b.join(n)));
    }
    am.len() != bm.len() || fs::read(a).ok() != fs::read(b).ok()
}

fn copy_entry(s: &Path, t: &Path, smd: &fs::Metadata) -> io::Result<()> {
    let tmp = t.with_file_name(format!(
        ".sc-tmp-{}",
        t.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let _ = fs::remove_file(&tmp);
    if smd.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(s)?, &tmp)?;
    } else {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        io::copy(&mut File::open(s)?, &mut out)?;
        out.set_permissions(fs::Permissions::from_mode(smd.mode() & PERMISSION_MASK))?;
        if let Ok(m) = smd.modified() {
            let _ = out.set_modified(m);
        }
    }
    fs::rename(&tmp, t)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn sync_fingerprint_tracks_changes_and_skips_ignored_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        symlink("/etc/passwd", root.join("escape")).unwrap();

        let a = fingerprint(root).unwrap();
        assert_eq!(a, fingerprint(root).unwrap());
        assert_eq!(a.entries, 5);
        assert_eq!(
            a.to_string(),
            format!(
                "{}:{}:{}:{}",
                a.entries, a.bytes, a.newest_mtime_ns, a.newest_ctime_ns
            )
        );
        fs::write(root.join("src/new.txt"), "x").unwrap();
        assert_ne!(a, fingerprint(root).unwrap());

        // A change beneath an ignored path is no change.
        let ignore = IgnoreSet::new(["node_modules/"]).unwrap();
        let b = fingerprint_ignoring(root, &ignore).unwrap();
        assert_eq!(b.entries, 4);
        fs::write(root.join("node_modules/pkg/index.js"), "dep").unwrap();
        assert_eq!(b, fingerprint_ignoring(root, &ignore).unwrap());
        assert_ne!(
            fingerprint(root).unwrap().entries,
            b.entries,
            "the plain fingerprint sees it"
        );
        fs::write(root.join("src/main.rs"), "fn main() { }\n").unwrap();
        assert_ne!(b, fingerprint_ignoring(root, &ignore).unwrap());
    }

    #[test]
    fn sync_mirror_apply_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host");
        let staging = dir.path().join("staging");
        let outside = dir.path().join("outside");
        fs::create_dir_all(target.join("gone/deep")).unwrap();
        fs::create_dir_all(target.join("keep")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(target.join("gone/deep/x"), "x").unwrap();
        fs::write(target.join("keep/old.txt"), "old").unwrap();
        fs::write(target.join("file-becomes-dir"), "f").unwrap();
        fs::create_dir(target.join("dir-becomes-file")).unwrap();
        // A host symlink where the guest now has a directory must be replaced, never
        // followed.
        symlink(&outside, target.join("link")).unwrap();

        fs::create_dir_all(staging.join("keep")).unwrap();
        fs::write(staging.join("keep/old.txt"), "new").unwrap();
        fs::write(staging.join("keep/added.txt"), "added").unwrap();
        fs::create_dir(staging.join("file-becomes-dir")).unwrap();
        fs::write(staging.join("dir-becomes-file"), "now a file").unwrap();
        fs::create_dir(staging.join("link")).unwrap();
        fs::write(staging.join("link/inside"), "safe").unwrap();
        symlink("../elsewhere", staging.join("guest-link")).unwrap();

        commit(
            &WorkspaceBacking::HostDir(target.clone()),
            &staging,
            &target,
        )
        .unwrap();
        assert!(!target.join("gone").exists());
        assert_eq!(
            fs::read_to_string(target.join("keep/old.txt")).unwrap(),
            "new"
        );
        assert_eq!(
            fs::read_to_string(target.join("keep/added.txt")).unwrap(),
            "added"
        );
        assert!(target.join("file-becomes-dir").is_dir());
        assert_eq!(
            fs::read_to_string(target.join("dir-becomes-file")).unwrap(),
            "now a file"
        );
        assert!(fs::symlink_metadata(target.join("link")).unwrap().is_dir());
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "symlink not followed"
        );
        assert_eq!(
            fs::read_link(target.join("guest-link")).unwrap(),
            Path::new("../elsewhere")
        );
        assert!(!staging.exists());
    }

    fn ignore_tree(dir: &Path) -> (PathBuf, PathBuf) {
        let target = dir.join("host");
        let staging = dir.join("staging");
        fs::create_dir_all(target.join("node_modules/pkg")).unwrap();
        fs::write(target.join("node_modules/pkg/index.js"), "host dep").unwrap();
        fs::create_dir_all(target.join("gone/node_modules")).unwrap();
        fs::write(target.join("gone/node_modules/kept.js"), "kept").unwrap();
        fs::write(target.join("gone/deleted.txt"), "x").unwrap();
        fs::create_dir_all(target.join("gone/sub")).unwrap();
        fs::write(target.join("gone/sub/deleted.txt"), "x").unwrap();
        fs::create_dir_all(target.join("src")).unwrap();
        fs::write(target.join("src/old.rs"), "old").unwrap();
        fs::write(target.join("src/debug.log"), "host log").unwrap();
        fs::write(target.join("stale.txt"), "x").unwrap();

        fs::create_dir_all(staging.join("src")).unwrap();
        fs::write(staging.join("src/new.rs"), "new").unwrap();
        (staging, target)
    }

    #[test]
    fn sync_mirror_apply_leaves_ignored_host_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (staging, target) = ignore_tree(dir.path());
        let ignore = IgnoreSet::new(["**/node_modules/", "**/*.log"]).unwrap();
        mirror_apply_ignoring(&staging, &target, &ignore).unwrap();
        // Ignored host paths survive although the sandbox never had them.
        assert_eq!(
            fs::read_to_string(target.join("node_modules/pkg/index.js")).unwrap(),
            "host dep"
        );
        assert_eq!(
            fs::read_to_string(target.join("src/debug.log")).unwrap(),
            "host log"
        );
        // Beneath a directory the sandbox deleted: the ignored part stays, the rest goes.
        assert_eq!(
            fs::read_to_string(target.join("gone/node_modules/kept.js")).unwrap(),
            "kept"
        );
        assert!(!target.join("gone/deleted.txt").exists());
        assert!(!target.join("gone/sub").exists());
        // Everything else mirrors as before.
        assert!(!target.join("stale.txt").exists());
        assert!(!target.join("src/old.rs").exists());
        assert_eq!(
            fs::read_to_string(target.join("src/new.rs")).unwrap(),
            "new"
        );

        // Without the ignore list the same apply deletes them: the default is unchanged.
        let dir = tempfile::tempdir().unwrap();
        let (staging, target) = ignore_tree(dir.path());
        mirror_apply(&staging, &target).unwrap();
        assert!(!target.join("node_modules").exists());
        assert!(!target.join("gone").exists());
        assert!(!target.join("src/debug.log").exists());
    }

    /// A guest that ignores the ignore list cannot write to an ignored host path.
    #[test]
    fn sync_mirror_apply_does_not_write_ignored_paths() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host");
        let staging = dir.path().join("staging");
        let outside = dir.path().join("outside");
        fs::create_dir_all(target.join("node_modules")).unwrap();
        fs::write(target.join("node_modules/dep.js"), "host").unwrap();
        fs::create_dir_all(target.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        // The host has a symlink at an ignored name; the guest sends a directory there.
        symlink(&outside, target.join("cache")).unwrap();

        fs::create_dir_all(staging.join("node_modules")).unwrap();
        fs::write(staging.join("node_modules/dep.js"), "guest").unwrap();
        fs::write(staging.join("node_modules/evil.js"), "guest").unwrap();
        fs::create_dir_all(staging.join("src")).unwrap();
        fs::write(staging.join("src/app.log"), "guest log").unwrap();
        fs::write(staging.join("src/ok.rs"), "ok").unwrap();
        fs::create_dir_all(staging.join("cache")).unwrap();
        fs::write(staging.join("cache/inside"), "guest").unwrap();

        let ignore = IgnoreSet::new(["node_modules/", "**/*.log", "cache"]).unwrap();
        mirror_apply_ignoring(&staging, &target, &ignore).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("node_modules/dep.js")).unwrap(),
            "host"
        );
        assert!(!target.join("node_modules/evil.js").exists());
        assert!(!target.join("src/app.log").exists());
        assert_eq!(fs::read_to_string(target.join("src/ok.rs")).unwrap(), "ok");
        assert!(
            fs::symlink_metadata(target.join("cache"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "ignored host symlink untouched"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "not followed");
    }

    #[test]
    fn sync_mirror_apply_refuses_to_drop_ignored_paths_for_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host");
        let staging = dir.path().join("staging");
        fs::create_dir_all(target.join("web/node_modules")).unwrap();
        fs::write(target.join("web/node_modules/dep.js"), "host").unwrap();
        fs::write(target.join("web/index.html"), "x").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("web"), "now a file").unwrap();
        let ignore = IgnoreSet::new(["**/node_modules/"]).unwrap();
        let err = mirror_apply_ignoring(&staging, &target, &ignore).unwrap_err();
        assert!(err.to_string().contains("holds ignored paths"), "{err}");
        assert_eq!(
            fs::read_to_string(target.join("web/node_modules/dep.js")).unwrap(),
            "host"
        );
        assert!(target.join("web").is_dir());
    }

    #[test]
    fn sync_managed_commit_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(data.join("old"), "1").unwrap();
        let staging = staging_dir(
            &WorkspaceBacking::ManagedDir(data.clone()),
            &data,
            Path::new("/nonexistent"),
            "sb-0",
        );
        assert_eq!(staging, dir.path().join(".sc-staging-sb-0"));
        fresh_staging(&staging).unwrap();
        fs::write(staging.join("new"), "2").unwrap();
        commit(&WorkspaceBacking::ManagedDir(data.clone()), &staging, &data).unwrap();
        assert!(!data.join("old").exists());
        assert_eq!(fs::read_to_string(data.join("new")).unwrap(), "2");
        assert_eq!(fs::metadata(&data).unwrap().mode() & 0o777, 0o700);
        assert!(!staging.exists());
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, ["data"]);
    }

    /// With ignore patterns a managed directory is mirrored in place, so the ignored host
    /// paths survive; a swap would drop them.
    #[test]
    fn sync_managed_commit_with_ignore_keeps_ignored_paths() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        fs::create_dir_all(data.join("target")).unwrap();
        fs::write(data.join("target/build.o"), "host build").unwrap();
        fs::write(data.join("old"), "1").unwrap();
        let backing = WorkspaceBacking::ManagedDir(data.clone());
        let staging = staging_dir(&backing, &data, Path::new("/nonexistent"), "sb-1");
        fresh_staging(&staging).unwrap();
        fs::write(staging.join("new"), "2").unwrap();
        let ignore = IgnoreSet::new(["target/"]).unwrap();
        commit_ignoring(&backing, &staging, &data, &ignore).unwrap();
        assert!(!data.join("old").exists());
        assert_eq!(fs::read_to_string(data.join("new")).unwrap(), "2");
        assert_eq!(
            fs::read_to_string(data.join("target/build.o")).unwrap(),
            "host build"
        );
        assert!(!staging.exists());
        assert!(matches!(
            commit(
                &WorkspaceBacking::BlockVolume(data.clone()),
                &staging,
                &data
            ),
            Err(SandboxError::Unimplemented(_))
        ));
    }

    // ---- names the host filesystem folds (review M1)

    /// `lstat` on a filesystem that folds letter case and Unicode normalisation: an entry
    /// is found under any spelling. (Enough of a fold for these tests: lower case, and one
    /// composed character.)
    fn folding_lookup(p: &Path) -> Option<fs::Metadata> {
        let fold = |n: &std::ffi::OsStr| {
            n.to_string_lossy()
                .to_lowercase()
                .replace("e\u{301}", "\u{e9}")
        };
        let want = fold(p.file_name()?);
        fs::read_dir(p.parent()?)
            .ok()?
            .flatten()
            .find(|e| fold(&e.file_name()) == want)
            .and_then(|e| fs::symlink_metadata(e.path()).ok())
    }

    fn folding(ignore: &IgnoreSet) -> Mirror<'_> {
        Mirror {
            lookup: folding_lookup,
            fold_case: false,
            ..Mirror::new(ignore, false)
        }
    }

    /// Every file beneath `root` with its content, to show a tree did not change.
    fn snapshot(root: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir).unwrap().flatten() {
                let p = e.path();
                if fs::symlink_metadata(&p).unwrap().is_dir() {
                    stack.push(p.clone());
                    out.push((p, String::new()));
                } else {
                    let content = fs::read_to_string(&p).unwrap();
                    out.push((p, content));
                }
            }
        }
        out.sort();
        out
    }

    /// The scenario of the review: the host ignores `.git/`, the sandbox sends `.GIT`.
    #[test]
    fn sync_mirror_refuses_another_spelling_of_an_ignored_host_path() {
        // (ignore pattern, host path, staged path, host spelling named in the error)
        let nfc = "caf\u{e9}";
        let nfd = "cafe\u{301}";
        let cases = [
            (
                ".git/",
                ".git/hooks/pre-commit",
                ".GIT/hooks/pre-commit",
                ".git",
            ),
            ("cache/", "cache/keep", "Cache/evil", "cache"),
            // Mixed case in a nested component.
            (
                "**/node_modules/",
                "web/node_modules/dep.js",
                "web/Node_Modules/dep.js",
                "web/node_modules",
            ),
            // A file pattern, and the alias is the file itself.
            ("secrets.env", "secrets.env", "Secrets.ENV", "secrets.env"),
            // Unicode: the host stores the composed form, the sandbox sends the decomposed.
            ("caf\u{e9}/", "caf\u{e9}/menu", "cafe\u{301}/menu", nfc),
            ("cafe\u{301}/", "cafe\u{301}/menu", "caf\u{e9}/menu", nfd),
        ];
        for (pattern, host, staged, spelling) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (target, staging) = (dir.path().join("host"), dir.path().join("staging"));
            for (root, rel, content) in [(&target, host, "host"), (&staging, staged, "guest")] {
                fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
                fs::write(root.join(rel), content).unwrap();
            }
            fs::write(staging.join("ok.txt"), "ok").unwrap();
            let before = snapshot(&target);

            let ignore = IgnoreSet::new([pattern]).unwrap();
            let err = folding(&ignore)
                .level(&staging, &target, Path::new(""))
                .unwrap_err()
                .to_string();
            assert!(err.contains("is the same entry as"), "{staged}: {err}");
            assert!(err.contains(&format!("`{spelling}` on the host")), "{err}");
            let after: Vec<_> = snapshot(&target)
                .into_iter()
                .filter(|(p, _)| !p.ends_with("ok.txt"))
                .collect();
            assert_eq!(before, after, "{staged}: the host tree changed");
        }
    }

    /// A rename that only changes the spelling is not an alias of anything kept: the old
    /// name is deleted first, then the new one is written.
    #[test]
    fn sync_mirror_applies_a_case_only_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (target, staging) = (dir.path().join("host"), dir.path().join("staging"));
        fs::create_dir_all(target.join("docs")).unwrap();
        fs::write(target.join("docs/readme.md"), "old").unwrap();
        fs::create_dir_all(staging.join("Docs")).unwrap();
        fs::write(staging.join("Docs/README.md"), "new").unwrap();
        let ignore = IgnoreSet::new(["**/node_modules/"]).unwrap();
        folding(&ignore)
            .level(&staging, &target, Path::new(""))
            .unwrap();
        assert_eq!(
            fs::read_to_string(target.join("Docs/README.md")).unwrap(),
            "new"
        );
        // Compare the stored names: on a host that folds case (APFS), `docs` still resolves.
        let names = |d: &Path| -> Vec<String> {
            fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(names(&target), ["Docs"]);
        assert_eq!(names(&target.join("Docs")), ["README.md"]);
    }

    /// Where the host folds case, a name that reaches an ignored path only that way is
    /// refused even when the host has nothing there yet.
    #[test]
    fn sync_mirror_refuses_a_case_variant_of_an_ignored_path_on_a_folding_host() {
        let dir = tempfile::tempdir().unwrap();
        let (target, staging) = (dir.path().join("host"), dir.path().join("staging"));
        fs::create_dir_all(target.join("src")).unwrap();
        fs::create_dir_all(staging.join("src")).unwrap();
        fs::create_dir_all(staging.join(".GIT/hooks")).unwrap();
        fs::write(staging.join(".GIT/hooks/pre-commit"), "evil").unwrap();
        let ignore = IgnoreSet::new([".git/"]).unwrap();
        let mirror = Mirror {
            fold_case: true,
            ..Mirror::new(&ignore, false)
        };
        let err = mirror
            .level(&staging, &target, Path::new(""))
            .unwrap_err()
            .to_string();
        assert!(err.contains("differs only in letter case"), "{err}");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1, "only `src`");

        // A host that tells the two names apart stores it as the distinct name it is.
        let mirror = Mirror {
            fold_case: false,
            ..Mirror::new(&ignore, false)
        };
        if case_sensitive(dir.path()) {
            mirror.level(&staging, &target, Path::new("")).unwrap();
            assert!(target.join(".GIT/hooks/pre-commit").exists());
        }
    }

    fn case_sensitive(dir: &Path) -> bool {
        fs::write(dir.join("CaseProbe"), "").unwrap();
        let sensitive = fs::symlink_metadata(dir.join("caseprobe")).is_err();
        fs::remove_file(dir.join("CaseProbe")).unwrap();
        sensitive
    }

    /// The same on a real filesystem that folds case (APFS by default). On a case-sensitive
    /// one there is nothing to show and the test passes without checking anything.
    #[test]
    fn sync_mirror_keeps_ignored_git_dir_on_a_real_case_insensitive_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        if case_sensitive(dir.path()) {
            eprintln!("skipped: the temporary directory is case-sensitive");
            return;
        }
        let (target, staging) = (dir.path().join("host"), dir.path().join("staging"));
        fs::create_dir_all(target.join(".git/hooks")).unwrap();
        fs::write(target.join(".git/hooks/pre-commit"), "host").unwrap();
        fs::create_dir_all(staging.join(".GIT/hooks")).unwrap();
        fs::write(staging.join(".GIT/hooks/pre-commit"), "evil").unwrap();
        fs::write(staging.join(".GIT/hooks/post-commit"), "evil").unwrap();
        let ignore = IgnoreSet::new([".git/"]).unwrap();
        for fold_case in [false, true] {
            let mirror = Mirror {
                fold_case,
                ..Mirror::new(&ignore, false)
            };
            assert!(mirror.level(&staging, &target, Path::new("")).is_err());
            assert_eq!(
                fs::read_to_string(target.join(".git/hooks/pre-commit")).unwrap(),
                "host"
            );
            assert!(!target.join(".git/hooks/post-commit").exists());
        }
    }

    // ---- git's control files

    #[test]
    fn sync_git_control_paths() {
        for yes in [
            ".git/hooks",
            ".git/config",
            ".git/config.worktree",
            ".git/commondir",
            ".GIT/Hooks",
            "vendor/lib/.git/config",
            ".git/modules/sub/hooks",
            ".git/modules/group/sub/config",
            ".git/worktrees/wt/config.worktree",
            ".git/worktrees/wt/commondir",
        ] {
            assert!(is_git_control_path(Path::new(yes)), "{yes}");
        }
        for no in [
            ".git",
            ".git/HEAD",
            ".git/refs/heads/config",
            ".git/refs/heads/hooks",
            ".git/objects/ab/cdef",
            ".git/worktrees/wt/HEAD",
            ".git/modules",
            "config",
            "hooks/pre-commit",
            ".gitignore",
            ".github/config",
            "src/.gitx/config",
        ] {
            assert!(!is_git_control_path(Path::new(no)), "{no}");
        }
    }

    fn git_trees(dir: &Path) -> (PathBuf, PathBuf) {
        let (target, staging) = (dir.join("host"), dir.join("staging"));
        for (root, who) in [(&target, "host"), (&staging, "guest")] {
            fs::create_dir_all(root.join(".git/hooks")).unwrap();
            fs::create_dir_all(root.join(".git/modules/sub/hooks")).unwrap();
            fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
            fs::write(root.join(".git/config"), who).unwrap();
            fs::write(root.join(".git/hooks/pre-commit"), who).unwrap();
            fs::write(root.join(".git/modules/sub/config"), who).unwrap();
            fs::write(root.join(".git/HEAD"), who).unwrap();
            fs::write(root.join(".git/refs/heads/main"), who).unwrap();
            fs::write(root.join("main.rs"), who).unwrap();
        }
        fs::write(target.join(".git/hooks/host-only"), "host").unwrap();
        fs::write(staging.join(".git/hooks/post-checkout"), "guest").unwrap();
        fs::write(staging.join(".git/modules/sub/hooks/pre-push"), "guest").unwrap();
        fs::write(staging.join(".git/commondir"), "../evil").unwrap();
        (staging, target)
    }

    /// With the guard, a copy back updates the repository (HEAD, refs, objects) but never
    /// the files git runs commands from.
    #[test]
    fn sync_commit_guarded_keeps_git_control_files() {
        let dir = tempfile::tempdir().unwrap();
        let (staging, target) = git_trees(dir.path());
        let backing = WorkspaceBacking::HostDir(target.clone());
        commit_guarded(&backing, &staging, &target, &IgnoreSet::empty(), true).unwrap();
        let read = |rel: &str| fs::read_to_string(target.join(rel)).unwrap();
        assert_eq!(read(".git/config"), "host");
        assert_eq!(read(".git/hooks/pre-commit"), "host");
        assert_eq!(read(".git/hooks/host-only"), "host");
        assert_eq!(read(".git/modules/sub/config"), "host");
        assert!(!target.join(".git/hooks/post-checkout").exists());
        assert!(!target.join(".git/modules/sub/hooks/pre-push").exists());
        assert!(!target.join(".git/commondir").exists());
        // Everything else is the sandbox's.
        assert_eq!(read(".git/HEAD"), "guest");
        assert_eq!(read(".git/refs/heads/main"), "guest");
        assert_eq!(read("main.rs"), "guest");

        // A sandbox that deleted `.git`, or made it a file that points elsewhere, does not
        // get rid of them either.
        for replace_with_file in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (staging, target) = git_trees(dir.path());
            fs::remove_dir_all(staging.join(".git")).unwrap();
            if replace_with_file {
                fs::write(staging.join(".git"), "gitdir: evil").unwrap();
            }
            let none = IgnoreSet::empty();
            let mirror = Mirror::new(&none, true);
            let res = mirror.level(&staging, &target, Path::new(""));
            assert_eq!(res.is_err(), replace_with_file, "{res:?}");
            assert!(target.join(".git").is_dir());
            assert_eq!(
                fs::read_to_string(target.join(".git/config")).unwrap(),
                "host"
            );
            assert_eq!(
                fs::read_to_string(target.join(".git/hooks/pre-commit")).unwrap(),
                "host"
            );
            assert!(!target.join(".git/HEAD").exists() || replace_with_file);
        }
    }

    /// The count behind the warning: only entries the sandbox really changed.
    #[test]
    fn sync_git_guard_counts_only_changed_control_files() {
        let dir = tempfile::tempdir().unwrap();
        let (staging, target) = git_trees(dir.path());
        let none = IgnoreSet::empty();
        let mirror = Mirror::new(&none, true);
        mirror.level(&staging, &target, Path::new("")).unwrap();
        // `config`, `hooks`, `commondir`, and the submodule's `config` and `hooks`.
        assert_eq!(mirror.git_kept.get(), 5);

        let dir = tempfile::tempdir().unwrap();
        let (target, staging) = (dir.path().join("host"), dir.path().join("staging"));
        for root in [&target, &staging] {
            fs::create_dir_all(root.join(".git/hooks")).unwrap();
            fs::write(root.join(".git/config"), "same").unwrap();
            fs::write(root.join(".git/hooks/pre-commit"), "same").unwrap();
        }
        let none = IgnoreSet::empty();
        let mirror = Mirror::new(&none, true);
        mirror.level(&staging, &target, Path::new("")).unwrap();
        assert_eq!(mirror.git_kept.get(), 0);
    }

    /// Without the guard (the Firecracker drive copy, or `allow_git_control_writes`) the
    /// tree is mirrored as it is.
    #[test]
    fn sync_commit_without_the_guard_writes_git_control_files() {
        let dir = tempfile::tempdir().unwrap();
        let (staging, target) = git_trees(dir.path());
        let backing = WorkspaceBacking::HostDir(target.clone());
        commit_ignoring(&backing, &staging, &target, &IgnoreSet::empty()).unwrap();
        assert_eq!(
            fs::read_to_string(target.join(".git/config")).unwrap(),
            "guest"
        );
        assert!(target.join(".git/hooks/post-checkout").exists());
        assert!(!target.join(".git/hooks/host-only").exists());
    }
}
