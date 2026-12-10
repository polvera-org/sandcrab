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
fn target_file_mode(mode: u32) -> Option<u32> {
    (mode & 0o170000 == 0o100000).then_some(mode & 0o755)
}
fn target_dir_mode(mode: u32) -> Option<u32> {
    (mode & 0o170000 == 0o040000).then_some(mode & 0o755)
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

fn walk(
    dir: &OwnedFd,
    dev: u64,
    depth: usize,
    remaining: &mut usize,
    visit: &mut impl FnMut(&OwnedFd, &CStr, &Stat, Option<&OwnedFd>) -> io::Result<()>,
) -> io::Result<()> {
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if depth > MAX_DEPTH || *remaining == 0 {
            return Err(io::Error::other("share walk limit reached"));
        }
        *remaining -= 1;
        let st = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if identity(&st).0 != dev {
            continue;
        }
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory => {
                let child = fs::openat(dir, name, FLAGS | OFlags::DIRECTORY, Mode::empty())?;
                if identity(&fs::fstat(&child)?) != identity(&st) {
                    return Err(io::Error::other("directory replaced"));
                }
                walk(&child, dev, depth + 1, remaining, visit)?;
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
            let result = root(share).and_then(|fd| {
                let id = identity(&fs::fstat(&fd)?);
                seen.insert(id);
                let mut remaining = limit;
                walk(&fd, id.0, 1, &mut remaining, &mut |_, _, st, _| {
                    seen.insert(identity(st));
                    Ok(())
                })
            });
            match result {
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
            let result = root(&share).and_then(|fd| {
                let mut remaining = MAX_ENTRIES;
                walk(
                    &fd,
                    identity(&fs::fstat(&fd)?).0,
                    1,
                    &mut remaining,
                    &mut |parent, name, st, dir| {
                        let expected = if dir.is_some() { 0o700 } else { 0o600 };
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
            (0o755, 0o755),
            (0o644, 0o644),
            (0o600, 0o600),
            (0o700, 0o700),
            (0o777, 0o755),
            (0o666, 0o644),
            (0o4755, 0o755),
            (0o444, 0o444),
        ] {
            assert_eq!(target_file_mode(0o100000 | guest), Some(host));
        }
        for kind in [0o010000, 0o020000, 0o060000, 0o140000] {
            assert_eq!(target_file_mode(kind | 0o755), None);
        }
        assert_eq!(target_dir_mode(0o40777), Some(0o755));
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
            ("exec", 0o755),
            ("readonly/plain", 0o644),
            ("wide", 0o755),
            ("write", 0o644),
            ("suid", 0o755),
            ("secret", 0o600),
            ("fifo", 0o600),
            ("char", 0o600),
            ("replace", 0o755),
            ("readonly", 0o555),
            ("dir", 0o755),
            ("host", 0o600),
            ("ordinary", 0o644),
            ("renamed", 0o600),
        ] {
            assert_eq!(mode(name), expected, "{name}");
        }
        assert_eq!(outside.as_file().metadata().unwrap().mode() & 0o7777, 0o600);
        chmod("readonly", 0o700);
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
        assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o755);
        let mut buf = [0; 64];
        let n = fs::fgetxattr(&file, OVERRIDE_STAT_XATTR, &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], value);
    }
}
