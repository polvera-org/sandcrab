//! `crabd prepare` and `crabd seal`: the two privileged lifecycle steps of a sandbox whose
//! provider starts no program on its own (a cloud microVM without an init of ours).
//!
//! ```text
//! crabd prepare --config <file>   # root, once: sync roots, then `crabd serve --ws` as the user
//! crabd seal <path>...            # root, after the imports: read-only bind remount
//! ```
//!
//! They mirror `crabd init` on our own microVMs: a privileged step, then an unprivileged
//! daemon. The provider's exec API runs these two and nothing else; every tool call, process
//! and file goes through `crabd serve`.
//!
//! # `prepare`
//!
//! Reads a [`PrepareConfig`] (JSON), then:
//!
//! 1. picks the sandbox user: the config's, else the one that called `sudo`, else its own;
//! 2. creates every sync root owned by that user (one that exists must be an empty
//!    directory), and the default cwd when it is missing;
//! 3. gives the token file to that user with mode `0600`;
//! 4. starts `crabd serve --ws … --auth-token-file … --sync-root …` as that user, in its own
//!    session, with a clean environment, its log in a file, and `/` as its working
//!    directory (see "No handle from before the seal");
//! 5. waits until `serve` reports that its listener is bound (one line on a pipe), prints one
//!    JSON line ([`PrepareResult`]) and exits. `crabd serve` keeps running.
//!
//! A `serve` that exits or does not listen in time fails the step, with the end of its log.
//!
//! # `seal`
//!
//! Bind-mounts each directory over itself and remounts that read-only (`nosuid,nodev`, and
//! `noexec` where the filesystem beneath already has it). A write then fails with `EROFS`
//! for every user. Undoing it needs `CAP_SYS_ADMIN`, which the sandbox user does not have
//! unless the image gives it `sudo`. Run it before the first tool call: until then no process
//! of the sandbox user exists that could swap the directory. Linux only.
//!
//! # No handle from before the seal
//!
//! The seal covers a path, not the directory beneath it: a working directory or an open
//! descriptor taken before the seal still reaches the writable directory, and
//! `/proc/<pid>/cwd` hands it to every process of the same user. One process of the sandbox
//! user exists before the seal, `crabd serve`. So:
//!
//! - `serve` is started in `/`, never in the default cwd (which may be, or lie in, a
//!   directory that is sealed later). It needs no working directory of its own: every tool
//!   call and every program is given its directory explicitly, after the seal.
//! - `serve` keeps no descriptor of a sync root: an import opens what it writes and closes
//!   it before it answers.
//! - `seal` refuses a directory that the sandbox user could move out of the way, to build a
//!   writable one at the same path: one with an ancestor (above its parent) that this user
//!   may rename ([`movable_ancestor`]). The mount point itself cannot be renamed or removed
//!   while the mount is there.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    net::SocketAddr,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::mpsc,
    time::Duration,
};

use sandcrab_protocol::{
    PrepareConfig, PrepareResult, init::InitUser, prepare::DEFAULT_PREPARE_LOG_FILE,
};

use crate::{init::command::DEFAULT_PATH, sync::check_sync_root};

/// How long `prepare` waits for `crabd serve` to listen.
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// What `crabd serve --detach` writes on its stdout once its listener is bound.
pub const READY_LINE: &str = "ready\n";

/// `crabd prepare --config <file>`.
pub fn main(args: &[OsString]) -> ExitCode {
    let config = match args {
        [flag, path] if flag == "--config" => PathBuf::from(path),
        _ => {
            eprintln!("usage: crabd prepare --config <file>");
            return ExitCode::from(2);
        }
    };
    let run = || -> io::Result<PrepareResult> {
        let raw = fs::read(&config).map_err(|e| ctx(e, format!("read {}", config.display())))?;
        let parsed: PrepareConfig = serde_json::from_slice(&raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {e}", config.display()),
            )
        })?;
        prepare(&parsed, &std::env::current_exe()?, READY_TIMEOUT)
    };
    match run() {
        Ok(result) => {
            println!(
                "{}",
                serde_json::to_string(&result).expect("a plain struct serializes")
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("crabd prepare: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `crabd seal <path>...`.
pub fn seal_main(args: &[OsString]) -> ExitCode {
    if args.is_empty() || args.iter().any(|a| a.as_encoded_bytes().starts_with(b"-")) {
        eprintln!("usage: crabd seal <path>...");
        return ExitCode::from(2);
    }
    for path in args {
        if let Err(e) = seal(Path::new(path)) {
            eprintln!("crabd seal: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn ctx(e: io::Error, what: impl std::fmt::Display) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// A [`PrepareConfig`] whose values were checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub listen: SocketAddr,
    pub auth_token_file: PathBuf,
    pub default_cwd: PathBuf,
    pub sync_roots: Vec<PathBuf>,
    pub log_file: PathBuf,
    pub user: InitUser,
    pub env: Vec<(String, String)>,
}

/// An absolute path without `..`, normalised.
fn absolute(what: &str, path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid(format!(
            "`{what}` must be an absolute path without `..`: {}",
            path.display()
        )));
    }
    Ok(crate::context::normalize_lexical(path))
}

/// The sandbox user: the config's, else the caller of `sudo`, else `me`.
fn pick_user(
    config: Option<&InitUser>,
    sudo: Option<(&str, &str)>,
    me: (u32, u32),
) -> io::Result<InitUser> {
    if let Some(u) = config {
        return Ok(u.clone());
    }
    let (uid, gid) = match sudo {
        Some((uid, gid)) => (
            uid.parse()
                .map_err(|_| invalid(format!("SUDO_UID is not a uid: {uid}")))?,
            gid.parse()
                .map_err(|_| invalid(format!("SUDO_GID is not a gid: {gid}")))?,
        ),
        None => me,
    };
    Ok(InitUser {
        uid,
        gid,
        home: None,
        name: None,
    })
}

/// Check `config` and pick the user. `sudo` is `SUDO_UID` and `SUDO_GID`, `me` the effective
/// uid and gid of this process.
pub fn check(
    config: &PrepareConfig,
    sudo: Option<(&str, &str)>,
    me: (u32, u32),
) -> io::Result<Prepared> {
    let listen: SocketAddr = config
        .listen
        .parse()
        .map_err(|_| invalid(format!("`listen` must be <ip>:<port>: {}", config.listen)))?;
    if listen.port() == 0 {
        return Err(invalid("`listen` needs a fixed port"));
    }
    let user = pick_user(config.user.as_ref(), sudo, me)?;
    if me.0 != 0 && (user.uid, user.gid) != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "only root can start crabd serve as {}:{} (this is {}:{})",
                user.uid, user.gid, me.0, me.1
            ),
        ));
    }
    for (k, v) in &config.env {
        if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
            return Err(invalid(format!("`env` has a bad variable: {k:?}")));
        }
    }
    Ok(Prepared {
        listen,
        auth_token_file: absolute("auth_token_file", &config.auth_token_file)?,
        default_cwd: absolute("default_cwd", &config.default_cwd)?,
        sync_roots: config
            .sync_roots
            .iter()
            .map(|r| check_sync_root(r))
            .collect::<io::Result<_>>()?,
        log_file: absolute(
            "log_file",
            config
                .log_file
                .as_deref()
                .unwrap_or(Path::new(DEFAULT_PREPARE_LOG_FILE)),
        )?,
        user,
        env: config
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    })
}

/// `crabd serve` as the sandbox user: `--ws`, the token file, the default cwd, one
/// `--sync-root` per root, detached (its own session, readiness on stdout). The environment is cleared and rebuilt, so
/// nothing of the caller's (`sudo`'s) reaches a tool process. `me` is this process's
/// effective uid and gid: the drop is asked for only when the user differs.
///
/// The privilege drop is `std`'s, between `fork` and `exec`, in the safe order:
/// `setgroups(0)` (when the parent is root), `setgid`, `setuid`.
#[must_use]
pub fn serve_command(exe: &Path, p: &Prepared, me: (u32, u32)) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg0("crabd")
        .arg("serve")
        .arg("--ws")
        .arg(p.listen.to_string())
        .arg("--auth-token-file")
        .arg(&p.auth_token_file)
        .arg("--default-cwd")
        .arg(&p.default_cwd)
        .arg("--detach");
    for root in &p.sync_roots {
        cmd.arg("--sync-root").arg(root);
    }
    // Not the default cwd: `serve` lives through the seal, and a working directory taken
    // before it would stay writable (see the module docs).
    cmd.current_dir("/")
        .env_clear()
        .env("PATH", DEFAULT_PATH)
        .env(
            "HOME",
            p.user.home.as_deref().unwrap_or(p.default_cwd.as_path()),
        )
        .stdin(Stdio::null())
        // The readiness pipe; `serve` swaps it for /dev/null after its one line.
        .stdout(Stdio::piped());
    if let Some(name) = &p.user.name {
        cmd.env("USER", name).env("LOGNAME", name);
    }
    // Config env last so it can override the defaults above.
    cmd.envs(p.env.iter().map(|(k, v)| (OsStr::new(k), OsStr::new(v))));
    if (p.user.uid, p.user.gid) != me {
        cmd.uid(p.user.uid).gid(p.user.gid);
    }
    cmd
}

/// Make `dir` a directory of the sandbox user. With `must_be_empty`, one that exists must be
/// an empty directory (an import needs that, and an existing tree is not ours to hand over).
fn own_dir(dir: &Path, user: &InitUser, me: (u32, u32), must_be_empty: bool) -> io::Result<()> {
    let created = match fs::symlink_metadata(dir) {
        Ok(md) if md.is_dir() => {
            if !must_be_empty {
                return Ok(());
            }
            if fs::read_dir(dir)?.next().is_some() {
                return Err(invalid(format!(
                    "{} exists and is not empty",
                    dir.display()
                )));
            }
            false
        }
        Ok(_) => return Err(invalid(format!("{} is not a directory", dir.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|e| ctx(e, format!("create {}", dir.display())))?;
            true
        }
        Err(e) => return Err(ctx(e, format!("stat {}", dir.display()))),
    };
    if (user.uid, user.gid) != me {
        chown(dir, Some(user.uid), Some(user.gid))
            .map_err(|e| ctx(e, format!("chown {}", dir.display())))?;
    }
    if created {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Run the steps of the module docs. `exe` is the `crabd` binary to start.
pub fn prepare(config: &PrepareConfig, exe: &Path, ready: Duration) -> io::Result<PrepareResult> {
    let me = (
        rustix::process::geteuid().as_raw(),
        rustix::process::getegid().as_raw(),
    );
    let (sudo_uid, sudo_gid) = (std::env::var("SUDO_UID"), std::env::var("SUDO_GID"));
    let sudo = match (&sudo_uid, &sudo_gid) {
        (Ok(u), Ok(g)) if me.0 == 0 => Some((u.as_str(), g.as_str())),
        _ => None,
    };
    let p = check(config, sudo, me)?;

    for root in &p.sync_roots {
        own_dir(root, &p.user, me, true)?;
    }
    own_dir(&p.default_cwd, &p.user, me, false)?;

    let token = &p.auth_token_file;
    if !fs::symlink_metadata(token)
        .map_err(|e| ctx(e, format!("token file {}", token.display())))?
        .is_file()
    {
        return Err(invalid(format!(
            "token file {} is not a regular file",
            token.display()
        )));
    }
    if (p.user.uid, p.user.gid) != me {
        chown(token, Some(p.user.uid), Some(p.user.gid))
            .map_err(|e| ctx(e, format!("chown {}", token.display())))?;
    }
    fs::set_permissions(token, fs::Permissions::from_mode(0o600))?;

    // Never through a symlink: the default log path is in a world-writable directory.
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&p.log_file)
        .map_err(|e| ctx(e, format!("open log {}", p.log_file.display())))?;
    let mut log_end = log.try_clone()?;
    let start_len = log_end.metadata()?.len();

    let mut cmd = serve_command(exe, &p, me);
    cmd.stderr(Stdio::from(log));
    let mut child = cmd
        .spawn()
        .map_err(|e| ctx(e, format!("start {}", exe.display())))?;

    let stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(read.map(|_| line));
    });
    let ready_line = rx.recv_timeout(ready);
    if !matches!(&ready_line, Ok(Ok(line)) if line == READY_LINE) {
        // Exited already (then this is a no-op and `wait` has its status), or stuck.
        let _ = child.kill();
        let status = child.wait()?;
        let why = match ready_line {
            Err(_) => format!("crabd serve did not listen within {ready:?}"),
            Ok(_) => format!("crabd serve ended before it listened ({status})"),
        };
        let mut text = String::new();
        let _ = log_end
            .seek(SeekFrom::Start(start_len))
            .and_then(|_| (&mut log_end).take(4096).read_to_string(&mut text));
        return Err(io::Error::other(format!("{why}; its log: {}", text.trim())));
    }
    Ok(PrepareResult {
        serve_pid: child.id(),
        uid: p.user.uid,
        gid: p.user.gid,
    })
}

/// Make the directory `path` read-only for every user (see the module docs).
#[cfg(target_os = "linux")]
pub fn seal(path: &Path) -> io::Result<()> {
    use rustix::{
        fs::StatVfsMountFlags,
        mount::{MountFlags, UnmountFlags, mount_bind, mount_remount, unmount},
    };
    let path = check_sync_root(path)?;
    let md = fs::symlink_metadata(&path).map_err(|e| ctx(e, format!("stat {}", path.display())))?;
    if !md.is_dir() {
        return Err(invalid(format!("{} is not a directory", path.display())));
    }
    // `prepare` gave the directory to the sandbox user: its owner is who must not get around
    // the seal.
    if let Some(ancestor) = movable_ancestor(&path, md.uid(), md.gid())? {
        return Err(invalid(format!(
            "cannot seal {}: its owner (uid {}) may rename {} and put a writable directory in \
             its place; mount it where every directory above its parent belongs to another user",
            path.display(),
            md.uid(),
            ancestor.display()
        )));
    }
    let mut flags = MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV;
    // A remount may not drop `noexec` (and a read-only tree should not gain exec either).
    if rustix::fs::statvfs(&path)?
        .f_flag
        .contains(StatVfsMountFlags::NOEXEC)
    {
        flags |= MountFlags::NOEXEC;
    }
    mount_bind(&path, &path).map_err(|e| ctx(e.into(), format!("bind {}", path.display())))?;
    if let Err(e) = mount_remount(&path, flags, "") {
        // Leave no writable bind mount behind that looks sealed.
        let _ = unmount(&path, UnmountFlags::DETACH);
        return Err(ctx(
            e.into(),
            format!("remount {} read-only", path.display()),
        ));
    }
    Ok(())
}

/// The topmost ancestor of `path`, above its parent, that the user `uid:gid` may rename:
/// with it the user moves a sealed mount at `path` out of the way and builds a writable
/// directory at the same path. `None` when there is none, and always for root.
///
/// A directory can be renamed by who may write its parent; in a sticky parent only by the
/// owner of the directory or of the parent. The parent of `path` itself may be writable: a
/// mount point cannot be renamed or removed. Symlinks in `path` are resolved first. Access
/// lists and supplementary groups are not looked at (`crabd serve` runs with none).
pub fn movable_ancestor(path: &Path, uid: u32, gid: u32) -> io::Result<Option<PathBuf>> {
    if uid == 0 {
        return Ok(None);
    }
    let real = fs::canonicalize(path).map_err(|e| ctx(e, format!("resolve {}", path.display())))?;
    // `/`, then each directory down to the parent of `path`.
    let mut chain: Vec<&Path> = real.ancestors().skip(1).collect();
    chain.reverse();
    for pair in chain.windows(2) {
        let (dir, child) = (pair[0], pair[1]);
        let d = fs::metadata(dir).map_err(|e| ctx(e, format!("stat {}", dir.display())))?;
        let c =
            fs::symlink_metadata(child).map_err(|e| ctx(e, format!("stat {}", child.display())))?;
        let mode = d.mode();
        let writable = (d.uid() == uid && mode & 0o200 != 0)
            || (d.gid() == gid && mode & 0o020 != 0)
            || mode & 0o002 != 0;
        let sticky_allows = mode & 0o1000 == 0 || d.uid() == uid || c.uid() == uid;
        if writable && sticky_allows {
            return Ok(Some(child.to_path_buf()));
        }
    }
    Ok(None)
}

/// Make the directory `path` read-only for every user. Linux only.
#[cfg(not(target_os = "linux"))]
pub fn seal(path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("cannot seal {}: Linux only", path.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(extra: serde_json::Value) -> PrepareConfig {
        let mut v = json!({
            "listen": "0.0.0.0:7070",
            "auth_token_file": "/run/sandcrab/auth-token",
            "default_cwd": "/workspace",
            "sync_roots": ["/workspace", "/data//ro/"],
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn sync_prepare_picks_the_user() {
        let named = InitUser {
            uid: 7,
            gid: 8,
            home: Some("/home/dev".into()),
            name: Some("dev".into()),
        };
        // The config wins, then sudo's caller, then this process.
        let c = config(json!({"user": {"uid": 7, "gid": 8, "home": "/home/dev", "name": "dev"}}));
        assert_eq!(
            check(&c, Some(("1000", "1000")), (0, 0)).unwrap().user,
            named
        );
        let c = config(json!({}));
        let u = check(&c, Some(("1000", "1001")), (0, 0)).unwrap().user;
        assert_eq!((u.uid, u.gid), (1000, 1001));
        let u = check(&c, None, (501, 20)).unwrap().user;
        assert_eq!((u.uid, u.gid), (501, 20));
        assert!(check(&c, Some(("x", "1")), (0, 0)).is_err());
        // Without root there is no other user to become.
        let c = config(json!({"user": {"uid": 7, "gid": 8}}));
        let e = check(&c, None, (501, 20)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn sync_prepare_refuses_bad_values() {
        for bad in [
            json!({"listen": "7070"}),
            json!({"listen": "localhost:7070"}),
            json!({"listen": "0.0.0.0:0"}),
            json!({"auth_token_file": "token"}),
            json!({"default_cwd": "/a/../b"}),
            json!({"sync_roots": ["/"]}),
            json!({"sync_roots": ["rel"]}),
            json!({"sync_roots": ["/a/.."]}),
            json!({"log_file": "log"}),
            json!({"env": {"A=B": "x"}}),
            json!({"env": {"": "x"}}),
        ] {
            assert!(check(&config(bad.clone()), None, (0, 0)).is_err(), "{bad}");
        }
        let p = check(&config(json!({})), None, (0, 0)).unwrap();
        assert_eq!(
            p.sync_roots,
            [Path::new("/workspace"), Path::new("/data/ro")]
        );
        assert_eq!(p.log_file, Path::new(DEFAULT_PREPARE_LOG_FILE));
    }

    #[test]
    fn sync_prepare_serve_command() {
        let c = config(json!({
            "user": {"uid": 1000, "gid": 1001, "name": "dev"},
            "env": {"LANG": "C.UTF-8", "PATH": "/opt/bin"},
        }));
        let p = check(&c, None, (0, 0)).unwrap();
        let cmd = serve_command(Path::new("/opt/sandcrab/crabd"), &p, (0, 0));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "serve",
                "--ws",
                "0.0.0.0:7070",
                "--auth-token-file",
                "/run/sandcrab/auth-token",
                "--default-cwd",
                "/workspace",
                "--detach",
                "--sync-root",
                "/workspace",
                "--sync-root",
                "/data/ro",
            ]
        );
        // Never the default cwd: it may be sealed later (review M2).
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
        let env: std::collections::BTreeMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect();
        let get = |k: &str| env[OsStr::new(k)].as_deref();
        assert_eq!(get("HOME"), Some(OsStr::new("/workspace")));
        assert_eq!(get("USER"), Some(OsStr::new("dev")));
        assert_eq!(get("LANG"), Some(OsStr::new("C.UTF-8")));
        assert_eq!(get("PATH"), Some(OsStr::new("/opt/bin")), "config env wins");
    }

    /// Review M2, second way: a sealed mount can be moved out of the way by renaming a
    /// directory above it, if the sandbox user may do that.
    #[test]
    fn sync_seal_finds_an_ancestor_the_user_may_rename() {
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let mount = base.join("a/b/mount");
        fs::create_dir_all(&mount).unwrap();
        let md = fs::metadata(&base).unwrap();
        let (me, my_gid) = (md.uid(), md.gid());
        let chmod = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode));
        for dir in [&base, &base.join("a"), &base.join("a/b")] {
            chmod(dir, 0o755).unwrap();
        }
        // A user who owns nothing here and is in no group of these directories. (The
        // directories above the temporary one are the host's: only ours are looked at.)
        let (other, other_gid) = (me.wrapping_add(4242).max(1), my_gid.wrapping_add(4242));
        let below_base = |found: Option<PathBuf>| found.filter(|p| p.starts_with(&base));
        let find = |uid, gid| below_base(movable_ancestor(&mount, uid, gid).unwrap());

        assert_eq!(find(other, other_gid), None);
        assert_eq!(movable_ancestor(&mount, 0, 0).unwrap(), None, "root");
        // The parent of the mount point may be writable: a mount point cannot be renamed.
        chmod(&base.join("a/b"), 0o777).unwrap();
        assert_eq!(find(other, other_gid), None);
        // A writable directory above it: its child can be renamed.
        chmod(&base.join("a"), 0o777).unwrap();
        assert_eq!(find(other, other_gid), Some(base.join("a/b")));
        // Sticky: only the owner of the child (or of the directory) may.
        chmod(&base.join("a"), 0o1777).unwrap();
        assert_eq!(find(other, other_gid), None);
        // Group-writable counts for the user's group only.
        chmod(&base.join("a"), 0o775).unwrap();
        assert_eq!(find(other, other_gid), None);
        assert_eq!(find(other, my_gid), Some(base.join("a/b")));
        // The owner of the tree can rename anything in it (unless it is root's).
        if me != 0 {
            chmod(&base.join("a"), 0o755).unwrap();
            let found = movable_ancestor(&mount, me, my_gid).unwrap().unwrap();
            assert!(
                base.starts_with(&found) || found.starts_with(&base),
                "{found:?}"
            );
        }
        // A symlink on the way is resolved, not trusted.
        std::os::unix::fs::symlink(base.join("a"), base.join("link")).unwrap();
        chmod(&base.join("a"), 0o777).unwrap();
        let via = movable_ancestor(&base.join("link/b/mount"), other, other_gid).unwrap();
        assert_eq!(below_base(via), Some(base.join("a/b")));
    }

    #[test]
    fn sync_prepare_owns_only_empty_or_new_roots() {
        let t = tempfile::tempdir().unwrap();
        let me = (
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        );
        let user = InitUser {
            uid: me.0,
            gid: me.1,
            home: None,
            name: None,
        };
        let new = t.path().join("a/b");
        own_dir(&new, &user, me, true).unwrap();
        assert!(new.is_dir());
        own_dir(&new, &user, me, true).unwrap();
        fs::write(new.join("f"), b"x").unwrap();
        assert!(own_dir(&new, &user, me, true).is_err(), "not empty");
        own_dir(&new, &user, me, false).unwrap();
        assert!(own_dir(&new.join("f"), &user, me, false).is_err(), "a file");
        std::os::unix::fs::symlink(&new, t.path().join("link")).unwrap();
        assert!(
            own_dir(&t.path().join("link"), &user, me, true).is_err(),
            "a symlink is not followed"
        );
    }
}
