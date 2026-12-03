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
//! Everything here is blocking; call it from `spawn_blocking`. It serves both core's sync
//! through `crabd` and the Firecracker backend's drive-based copy.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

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

/// Commit `staging` as the new content of `target`, leaving every host path `ignore`
/// matches as it is. `staging` is gone afterwards.
///
/// - `ManagedDir`, no ignore patterns: swap the directories (`RENAME_EXCHANGE` where
///   available, else two renames), keeping `target`'s mode, then delete the old tree.
/// - `HostDir`, or any backing with ignore patterns: mirror-apply in place (entries absent
///   from staging are deleted; files and symlinks are replaced by rename, or copied across
///   filesystems). Not atomic: a crash mid-apply leaves a mix, which is the documented
///   trade-off for user directories.
pub fn commit_ignoring(
    backing: &WorkspaceBacking,
    staging: &Path,
    target: &Path,
    ignore: &IgnoreSet,
) -> Result<()> {
    match backing {
        WorkspaceBacking::ManagedDir(_) if ignore.is_empty() => swap_dirs(staging, target),
        WorkspaceBacking::ManagedDir(_) | WorkspaceBacking::HostDir(_) => {
            mirror_apply_ignoring(staging, target, ignore).map_err(|e| {
                SandboxError::Workspace(format!(
                    "applying sync-back to {} failed midway: {e}",
                    target.display()
                ))
            })?;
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
pub fn mirror_apply_ignoring(staging: &Path, target: &Path, ignore: &IgnoreSet) -> io::Result<()> {
    mirror_level(staging, target, Path::new(""), ignore)
}

fn mirror_level(staging: &Path, target: &Path, rel: &Path, ignore: &IgnoreSet) -> io::Result<()> {
    let names: BTreeSet<_> = fs::read_dir(staging)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<io::Result<_>>()?;
    // 1. Delete what the guest deleted.
    for e in fs::read_dir(target)? {
        let e = e?;
        if !names.contains(&e.file_name()) {
            remove_unignored(&e.path(), &rel.join(e.file_name()), ignore)?;
        }
    }
    // 2. Add / replace.
    for name in &names {
        let s = staging.join(name);
        let t = target.join(name);
        let child_rel = rel.join(name);
        let smd = fs::symlink_metadata(&s)?;
        let tmd = fs::symlink_metadata(&t).ok();
        if ignore.matches(&child_rel, smd.is_dir())
            || tmd
                .as_ref()
                .is_some_and(|md| ignore.matches(&child_rel, md.is_dir()))
        {
            continue;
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
            mirror_level(&s, &t, &child_rel, ignore)?;
            fs::set_permissions(
                &t,
                fs::Permissions::from_mode(smd.mode() & DIR_PERMISSION_MASK),
            )?;
        } else {
            if tmd.is_some_and(|md| md.is_dir()) && !remove_unignored(&t, &child_rel, ignore)? {
                return Err(io::Error::other(format!(
                    "`{}` is no longer a directory in the sandbox, but the host directory \
                     holds ignored paths",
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

/// Remove `p` (at `rel` beneath the mirror root) except what `ignore` matches; `false` when
/// something was kept, and with it every directory above it. Never follows a symlink.
fn remove_unignored(p: &Path, rel: &Path, ignore: &IgnoreSet) -> io::Result<bool> {
    let md = fs::symlink_metadata(p)?;
    if ignore.matches(rel, md.is_dir()) {
        return Ok(false);
    }
    if !md.is_dir() {
        fs::remove_file(p)?;
        return Ok(true);
    }
    if ignore.is_empty() {
        fs::remove_dir_all(p)?;
        return Ok(true);
    }
    let mut emptied = true;
    for e in fs::read_dir(p)? {
        let e = e?;
        emptied &= remove_unignored(&e.path(), &rel.join(e.file_name()), ignore)?;
    }
    if emptied {
        fs::remove_dir(p)?;
    }
    Ok(emptied)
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
}
