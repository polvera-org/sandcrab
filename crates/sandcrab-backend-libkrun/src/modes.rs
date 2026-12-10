use crate::helper_proto::VirtioFsShare;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use std::{collections::HashSet, ffi::CStr, io, os::fd::OwnedFd};

const OVERRIDE_STAT_XATTR: &str = "user.containers.override_stat";
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 250_000;
const FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

fn parse_override_mode(value: &[u8]) -> Option<u32> {
    let mut fields = std::str::from_utf8(value).ok()?.split(':');
    let (uid, gid, mode) = (fields.next()?, fields.next()?, fields.next()?);
    if uid.is_empty()
        || gid.is_empty()
        || fields.next().is_some()
        || !mode.bytes().all(|b| matches!(b, b'0'..=b'7'))
    {
        return None;
    }
    u32::from_str_radix(mode, 8).ok().filter(|m| *m <= 0o177777)
}
/// Restored modes keep owner bits only: never group or other, whatever the guest set.
fn target_file_mode(mode: u32) -> Option<u32> {
    (mode & 0o170000 == 0o100000).then_some(if mode & 0o111 != 0 { 0o700 } else { 0o600 })
}
fn target_dir_mode(mode: u32) -> Option<u32> {
    (mode & 0o170000 == 0o040000).then_some(0o700)
}

type Identity = (u64, u64);
fn identity(st: &Stat) -> Identity {
    (st.st_dev as _, st.st_ino as _)
}

fn root(share: &VirtioFsShare) -> io::Result<OwnedFd> {
    let fd = fs::open(&share.host_path, FLAGS | OFlags::DIRECTORY, Mode::empty())?;
    let id = identity(&fs::fstat(&fd)?);
    if share.identity.is_none_or(|s| (s.dev, s.ino) != id) {
        return Err(io::Error::other("share root identity changed"));
    }
    Ok(fd)
}

/// Why a walk stopped. Only the cap and errors the phase cannot skip stop it.
#[derive(Debug)]
enum Stop {
    Limit,
    Io(io::Error),
}
impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rustix::io::Errno> for Stop {
    fn from(e: rustix::io::Errno) -> Self {
        Self::Io(e.into())
    }
}
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit => f.write_str("share walk limit reached"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Capture,
    Reconcile,
}
impl Phase {
    /// Per-entry error policy. At capture an entry that vanished, or one the host user (and so
    /// libkrun's server, which runs as that user) cannot reach, hides nothing from the guest;
    /// any other error fails the baseline closed. At destroy every entry is best effort.
    fn skip(self, e: io::Error) -> Result<(), Stop> {
        use io::ErrorKind::{NotFound, PermissionDenied};
        match (self, e.kind()) {
            (Self::Reconcile, _) => {
                tracing::debug!(error=%e,"skipping share entry");
                Ok(())
            }
            (Self::Capture, NotFound | PermissionDenied) => Ok(()),
            (Self::Capture, _) => Err(Stop::Io(e)),
        }
    }
}

fn open_dir(parent: &OwnedFd, name: &CStr, st: &Stat) -> io::Result<OwnedFd> {
    let child = fs::openat(parent, name, FLAGS | OFlags::DIRECTORY, Mode::empty())?;
    if identity(&fs::fstat(&child)?) != identity(st) {
        return Err(io::Error::other("directory replaced"));
    }
    Ok(child)
}

/// Post-order walk of regular files and directories on `dev`. `visit` gets the directory's fd,
/// or `None` for a regular file and for a directory that could not be entered.
fn walk(
    dir: &OwnedFd,
    dev: u64,
    depth: usize,
    remaining: &mut usize,
    phase: Phase,
    visit: &mut impl FnMut(&OwnedFd, &CStr, &Stat, Option<&OwnedFd>) -> io::Result<()>,
) -> Result<(), Stop> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if depth > MAX_DEPTH || *remaining == 0 {
            return Err(Stop::Limit);
        }
        *remaining -= 1;
        let st = match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(e) => {
                phase.skip(e.into())?;
                continue;
            }
        };
        if identity(&st).0 != dev {
            continue;
        }
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                let child = match open_dir(dir, name, &st) {
                    Ok(child) => child,
                    Err(e) => {
                        let gone = e.kind() == io::ErrorKind::NotFound;
                        phase.skip(e)?;
                        if !gone {
                            // Its contents are out of reach, but the directory still exists.
                            visit(dir, name, &st, None)?;
                        }
                        continue;
                    }
                };
                match walk(&child, dev, depth + 1, remaining, phase, visit) {
                    Err(Stop::Io(e)) => phase.skip(e)?,
                    result => result?,
                }
                visit(dir, name, &st, Some(&child))?;
            }
            FileType::RegularFile => visit(dir, name, &st, None)?,
            _ => {}
        }
    }
    Ok(())
}

fn apply_mode(
    parent: &OwnedFd,
    name: &CStr,
    st: &Stat,
    dir: Option<&OwnedFd>,
    expected: rustix::fs::RawMode,
    read: &impl Fn(&OwnedFd) -> io::Result<Option<u32>>,
) -> io::Result<()> {
    let file;
    let fd = match dir {
        Some(d) => d,
        None => {
            file = fs::openat(parent, name, FLAGS, Mode::empty())?;
            &file
        }
    };
    let now = fs::fstat(fd)?;
    if identity(&now) != identity(st) || now.st_mode != st.st_mode {
        return Ok(());
    }
    let target = read(fd)?.and_then(if dir.is_some() {
        target_dir_mode
    } else {
        target_file_mode
    });
    if let Some(mode) = target.filter(|m| (*m as rustix::fs::RawMode) != expected) {
        fs::fchmod(fd, Mode::from_raw_mode(mode as _))?;
    }
    Ok(())
}

/// Records the identity of the share root and of every file and directory beneath it.
fn baseline(share: &VirtioFsShare, cap: usize, ids: &mut HashSet<Identity>) -> Result<(), Stop> {
    let fd = root(share)?;
    let id = identity(&fs::fstat(&fd)?);
    ids.insert(id);
    let mut remaining = cap;
    walk(
        &fd,
        id.0,
        1,
        &mut remaining,
        Phase::Capture,
        &mut |_, _, st, _| {
            ids.insert(identity(st));
            Ok(())
        },
    )
}

pub(crate) struct ShareModeTracker {
    shares: Vec<VirtioFsShare>,
    // A pre-existing inode can move between writable shares on the same device.
    preexisting: HashSet<Identity>,
}
impl ShareModeTracker {
    pub(crate) fn capture(shares: &[VirtioFsShare]) -> Self {
        Self::capture_with_limit(shares, MAX_ENTRIES)
    }
    fn capture_with_limit(shares: &[VirtioFsShare], limit: usize) -> Self {
        let mut tracked = Vec::new();
        let mut preexisting = HashSet::new();
        for share in shares.iter().filter(|s| !s.read_only) {
            let mut seen = HashSet::new();
            match baseline(share, limit, &mut seen) {
                Ok(()) => tracked.push(share.clone()),
                Err(e) => {
                    tracing::warn!(share=%share.tag,error=%e,"skipping incomplete share mode baseline")
                }
            }
            preexisting.extend(seen);
        }
        Self {
            shares: tracked,
            preexisting,
        }
    }
    pub(crate) fn reconcile(self) {
        self.reconcile_with(|fd| {
            let mut buf = [0; 128];
            let len = fs::fgetxattr(fd, OVERRIDE_STAT_XATTR, &mut buf[..])?;
            Ok(parse_override_mode(&buf[..len]))
        })
    }
    fn reconcile_with(self, read: impl Fn(&OwnedFd) -> io::Result<Option<u32>>) {
        for share in self.shares {
            let result = root(&share).map_err(Stop::Io).and_then(|fd| {
                let mut remaining = MAX_ENTRIES;
                walk(
                    &fd,
                    identity(&fs::fstat(&fd)?).0,
                    1,
                    &mut remaining,
                    Phase::Reconcile,
                    &mut |parent, name, st, dir| {
                        let expected = match (FileType::from_raw_mode(st.st_mode), dir) {
                            (FileType::Directory, Some(_)) => 0o700,
                            (FileType::RegularFile, None) => 0o600,
                            _ => return Ok(()),
                        };
                        if self.preexisting.contains(&identity(st))
                            || st.st_mode & 0o7777 != expected
                        {
                            return Ok(());
                        }
                        if let Err(e) = apply_mode(parent, name, st, dir, expected, &read) {
                            tracing::debug!(error=%e,"skipping share entry mode")
                        }
                        Ok(())
                    },
                )
            });
            if let Err(e) = result {
                tracing::warn!(error=%e,share=%share.tag,"share mode walk incomplete")
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_modes() {
        for (value, expected) in [
            ("501:20:0100755", Some(0o100755)),
            ("x:x:0100644", Some(0o100644)),
            ("501:20:040755", Some(0o40755)),
            ("1000:1000:0104755", Some(0o104755)),
            ("501:20:x", None),
            ("", None),
            ("0:0:0788", None),
        ] {
            assert_eq!(parse_override_mode(value.as_bytes()), expected);
        }
        for (guest, host) in [
            (0o755, 0o700),
            (0o644, 0o600),
            (0o600, 0o600),
            (0o700, 0o700),
            (0o777, 0o700),
            (0o666, 0o600),
            (0o4755, 0o700),
            (0o444, 0o600),
            (0o010, 0o700),
            (0o001, 0o700),
            (0o000, 0o600),
        ] {
            assert_eq!(target_file_mode(0o100000 | guest), Some(host));
        }
        for kind in [0o010000, 0o020000, 0o060000, 0o140000] {
            assert_eq!(target_file_mode(kind | 0o755), None);
        }
        assert_eq!(target_dir_mode(0o40777), Some(0o700));
        assert_eq!(target_dir_mode(0o40555), Some(0o700));
    }

    use crate::helper_proto::HostIdentity;
    use std::{
        fs as host,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    };
    fn share(path: &std::path::Path) -> VirtioFsShare {
        let m = host::metadata(path).unwrap();
        VirtioFsShare {
            tag: "ws0".into(),
            host_path: path.into(),
            read_only: false,
            identity: Some(HostIdentity {
                dev: m.dev(),
                ino: m.ino(),
            }),
        }
    }
    #[test]
    fn reconciles_only_new_inodes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let chmod = |name: &str, mode| {
            host::set_permissions(path.join(name), host::Permissions::from_mode(mode)).unwrap()
        };
        let mode = |name: &str| host::metadata(path.join(name)).unwrap().mode() & 0o7777;
        for name in ["private", "host", "ordinary", "replace"] {
            host::write(path.join(name), "old").unwrap();
            chmod(name, if name == "private" { 0o600 } else { 0o644 });
        }
        // Keep the replaced inode allocated so the fixture creates distinct identities.
        let _original = host::File::open(path.join("replace")).unwrap();
        let tracker = ShareModeTracker::capture(&[share(path)]);
        let truncated = ShareModeTracker::capture_with_limit(&[share(path)], 1);
        let mut ro = share(path);
        ro.read_only = true;
        let readonly = ShareModeTracker::capture(&[ro]);
        chmod("host", 0o600);
        host::rename(path.join("private"), path.join("renamed")).unwrap();
        let mut values = std::collections::HashMap::new();
        for (name, guest) in [
            ("exec", 0o100755),
            ("plain", 0o100644),
            ("wide", 0o100777),
            ("write", 0o100666),
            ("suid", 0o104755),
            ("secret", 0o100600),
            ("fifo", 0o010755),
            ("char", 0o020755),
            ("replacement", 0o100755),
        ] {
            host::write(path.join(name), "new").unwrap();
            chmod(name, 0o600);
            values.insert(host::metadata(path.join(name)).unwrap().ino(), guest);
        }
        host::rename(path.join("replacement"), path.join("replace")).unwrap();
        for (dir, guest) in [("dir", 0o40755), ("readonly", 0o40555)] {
            host::create_dir(path.join(dir)).unwrap();
            chmod(dir, 0o700);
            values.insert(host::metadata(path.join(dir)).unwrap().ino(), guest);
        }
        host::rename(path.join("plain"), path.join("readonly/plain")).unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        symlink(outside.path(), path.join("out")).unwrap();
        symlink(path.join("host"), path.join("in")).unwrap();
        for tracker in [readonly, truncated] {
            tracker.reconcile_with(|_| panic!("skipped share visited"));
        }
        tracker.reconcile_with(|fd| {
            Ok(Some(
                *values
                    .get(&identity(&fs::fstat(fd)?).1)
                    .unwrap_or(&0o100777),
            ))
        });
        for (name, expected) in [
            ("exec", 0o700),
            ("readonly/plain", 0o600),
            ("wide", 0o700),
            ("write", 0o600),
            ("suid", 0o700),
            ("secret", 0o600),
            ("fifo", 0o600),
            ("char", 0o600),
            ("replace", 0o700),
            ("readonly", 0o700),
            ("dir", 0o700),
            ("host", 0o600),
            ("ordinary", 0o644),
            ("renamed", 0o600),
        ] {
            assert_eq!(mode(name), expected, "{name}");
        }
        assert_eq!(outside.as_file().metadata().unwrap().mode() & 0o7777, 0o600);
        chmod("readonly", 0o700);
    }
    fn names(path: &std::path::Path) -> Vec<String> {
        host::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
    #[test]
    fn restored_modes_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let chmod = |name: &str, mode| {
            host::set_permissions(path.join(name), host::Permissions::from_mode(mode)).unwrap()
        };
        let mode = |name: &str| host::metadata(path.join(name)).unwrap().mode() & 0o7777;
        // A private file that existed before the session: never touched.
        host::write(path.join(".env"), "secret").unwrap();
        chmod(".env", 0o600);
        // Keep the replaced inode allocated so the new files cannot reuse its number.
        let _original = host::File::open(path.join(".env")).unwrap();
        let tracker = ShareModeTracker::capture(&[share(path)]);
        // Atomic edit after `chmod 644`: a new inode that the guest says is 0644.
        host::write(path.join(".env.new"), "edited").unwrap();
        host::rename(path.join(".env.new"), path.join(".env")).unwrap();
        // Created on the host mid-session at 0600, then chmod'ed by the guest.
        for name in ["script", "doc", "deploy_key"] {
            host::write(path.join(name), "x").unwrap();
            chmod(name, 0o600);
        }
        chmod(".env", 0o600);
        let guest = |fd: &OwnedFd| {
            let ino = identity(&fs::fstat(fd)?).1;
            let of = |n: &str| host::metadata(path.join(n)).unwrap().ino();
            Ok(Some(match ino {
                i if i == of("script") => 0o100755,
                i if i == of("doc") => 0o100644,
                _ => 0o100666,
            }))
        };
        tracker.reconcile_with(guest);
        for (name, expected) in [
            ("script", 0o700),
            ("doc", 0o600),
            (".env", 0o600),
            ("deploy_key", 0o600),
        ] {
            assert_eq!(mode(name), expected, "{name}");
        }
    }
    #[test]
    fn vanished_entries_do_not_stop_walks() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let mode = |name: &str| host::metadata(path.join(name)).unwrap().mode() & 0o7777;
        let tracker = ShareModeTracker::capture(&[share(path)]);
        for i in 0..8 {
            let name = path.join(format!("f{i}"));
            host::write(&name, "new").unwrap();
            host::set_permissions(name, host::Permissions::from_mode(0o600)).unwrap();
        }
        // Capture: the second entry vanishes after readdir listed it, before its statat.
        let order = names(path);
        let fd = root(&share(path)).unwrap();
        let dev = identity(&fs::fstat(&fd).unwrap()).0;
        let mut visited = Vec::new();
        let mut remaining = MAX_ENTRIES;
        walk(
            &fd,
            dev,
            1,
            &mut remaining,
            Phase::Capture,
            &mut |_, name, _, _| {
                if visited.is_empty() {
                    host::remove_file(path.join(&order[1])).unwrap();
                }
                visited.push(name.to_str().unwrap().to_owned());
                Ok(())
            },
        )
        .unwrap();
        let mut expected = order.clone();
        expected.remove(1);
        assert_eq!(visited, expected);
        // Reconcile: the same race on the remaining entries leaves the rest reconciled.
        let order = names(path);
        let first = std::cell::Cell::new(true);
        tracker.reconcile_with(|_| {
            if first.replace(false) {
                host::remove_file(path.join(&order[1])).unwrap();
            }
            Ok(Some(0o100644))
        });
        assert!(!path.join(&order[1]).exists());
        for (i, name) in order.iter().enumerate() {
            if i != 1 {
                assert_eq!(mode(name), 0o600, "{name}");
            }
        }
    }
    #[test]
    fn unreachable_directories_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let chmod = |name: &str, mode| {
            host::set_permissions(path.join(name), host::Permissions::from_mode(mode)).unwrap()
        };
        let mode = |name: &str| host::metadata(path.join(name)).unwrap().mode() & 0o7777;
        // A guest `chmod 000` reconciled by an earlier session.
        host::create_dir(path.join("locked")).unwrap();
        host::write(path.join("locked/inner"), "old").unwrap();
        chmod("locked", 0o000);
        if host::read_dir(path.join("locked")).is_ok() {
            // Mode bits do not bind this user (root): there is no unreachable directory.
            chmod("locked", 0o700);
            return;
        }
        let tracker = ShareModeTracker::capture(&[share(path)]);
        assert_eq!(tracker.shares.len(), 1, "the share keeps its baseline");
        let m = host::metadata(path.join("locked")).unwrap();
        assert!(tracker.preexisting.contains(&(m.dev(), m.ino())));
        // New this session, around a directory the guest locks.
        host::write(path.join("a"), "new").unwrap();
        host::create_dir(path.join("sealed")).unwrap();
        host::write(path.join("sealed/inner"), "new").unwrap();
        host::write(path.join("z"), "new").unwrap();
        for name in ["a", "sealed/inner", "z"] {
            chmod(name, 0o600);
        }
        chmod("sealed", 0o000);
        tracker.reconcile_with(|_| Ok(Some(0o100755)));
        for (name, expected) in [
            ("a", 0o700),
            ("z", 0o700),
            ("locked", 0o000),
            ("sealed", 0o000),
        ] {
            assert_eq!(mode(name), expected, "{name}");
        }
        chmod("locked", 0o700);
        chmod("sealed", 0o700);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn real_xattr_survives_reconciliation() {
        let tmp = tempfile::tempdir().unwrap();
        let tracker = ShareModeTracker::capture(&[share(tmp.path())]);
        let file = host::File::create(tmp.path().join("script")).unwrap();
        file.set_permissions(host::Permissions::from_mode(0o600))
            .unwrap();
        let value = b"x:x:0100755";
        fs::fsetxattr(&file, OVERRIDE_STAT_XATTR, value, fs::XattrFlags::empty()).unwrap();
        tracker.reconcile();
        assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o700);
        let mut buf = [0; 64];
        let n = fs::fgetxattr(&file, OVERRIDE_STAT_XATTR, &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], value);
    }
}
