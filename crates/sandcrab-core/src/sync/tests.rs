//! Workspace sync through the manager, against a real `crabd` served in-process: one
//! `sandcrab_guest::Server` per sandbox, whose "guest filesystem" is a temp directory.
//!
//! [`SyncBackend`] is a backend that cannot share a directory and reports `supports_sync`.
//! Its connector relays every connection to the sandbox's `crabd` and maps the guest path
//! of a sync verb into that temp directory. The same relay injects the faults: an export
//! that is cut, held, or answered by a hostile guest.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_guest::{ListenAddr, Server, ServerConfig, ToolContext};
use sandcrab_protocol::sync::{END_CHUNK, METHOD_WORKSPACE_EXPORT, encode_chunk_header};
use sandcrab_protocol::{HEADER_LEN, encode_frame, parse_header};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use super::*;
use crate::client::{BoxedStream, Connector};
use crate::testing::{FakeBackend, FakeEvent, bash};
use crate::{
    BackendCapabilities, BackendKind, BackendStatus, ControlHealth, LifecycleTimings,
    ManagerConfig, MountMode, MountPolicy, MountRoot, NetworkConfig, PinStore, PublishedPort,
    Reconnect, ReconnectPolicy, ResolvedSpec, RuntimeBackend, Sandbox, SandboxConfig,
    SandboxHandle, SandboxId, SandboxManager, StatusProbe, SyncSpec, TemplateRegistry,
    WorkspaceMount, WorkspaceRef, WorkspaceRegistry, WorkspaceState,
};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where guest path `guest` of a sandbox is on the test host.
fn guest_dir(root: &Path, guest: &Path) -> PathBuf {
    root.join(guest.strip_prefix("/").expect("absolute guest path"))
}

/// One sandbox of [`SyncBackend`]: its `crabd` and its filesystem.
#[derive(Debug)]
struct Guest {
    root: PathBuf,
    _stop: oneshot::Sender<()>,
    _dir: tempfile::TempDir,
}

#[derive(Debug)]
struct State {
    guests: Mutex<HashMap<SandboxId, Guest>>,
    spawned: AtomicU32,
    destroyed: Mutex<Vec<SandboxId>>,
    /// What `seal_read_only` was asked for.
    sealed: Mutex<Vec<PathBuf>>,
    imports: AtomicU32,
    /// Export connections opened, cut and hostile ones included.
    exports: AtomicU32,
    /// A file is put into every sync target before `crabd` starts, so the import is refused.
    prefill: AtomicBool,
    /// The next N exports are cut before they reach `crabd`.
    fail_exports: AtomicU32,
    /// Exports of this guest path are always cut.
    fail_export_of: Mutex<Option<PathBuf>>,
    /// `Some`: an export is answered with an ack and these bytes, not by `crabd`.
    hostile: Mutex<Option<Vec<u8>>>,
    /// `false` holds every export before it starts.
    gate: watch::Sender<bool>,
    /// New connections are refused.
    refusing: AtomicBool,
    relays: Mutex<Vec<tokio::task::AbortHandle>>,
    status: Mutex<BackendStatus>,
}

/// A backend that delivers every mount by sync.
#[derive(Debug, Clone)]
struct SyncBackend {
    state: Arc<State>,
    /// `Some`: handles opt in to the control reconnect, with a status probe.
    reconnect: Option<ReconnectPolicy>,
}

impl SyncBackend {
    fn new() -> Self {
        Self {
            state: Arc::new(State {
                guests: Mutex::default(),
                spawned: AtomicU32::new(0),
                destroyed: Mutex::default(),
                sealed: Mutex::default(),
                imports: AtomicU32::new(0),
                exports: AtomicU32::new(0),
                prefill: AtomicBool::new(false),
                fail_exports: AtomicU32::new(0),
                fail_export_of: Mutex::default(),
                hostile: Mutex::default(),
                gate: watch::channel(true).0,
                refusing: AtomicBool::new(false),
                relays: Mutex::default(),
                status: Mutex::new(BackendStatus::Running),
            }),
            reconnect: None,
        }
    }

    fn reconnecting() -> Self {
        Self {
            reconnect: Some(ReconnectPolicy::new(
                Duration::from_millis(10),
                Duration::from_millis(40),
                Duration::from_millis(150),
            )),
            ..Self::new()
        }
    }

    /// Guest path `guest` of sandbox `sb`, on the test host.
    fn guest(&self, sb: &Sandbox, guest: impl AsRef<Path>) -> PathBuf {
        let guests = lock(&self.state.guests);
        guest_dir(&guests[&sb.id()].root, guest.as_ref())
    }

    fn exports(&self) -> u32 {
        self.state.exports.load(Ordering::SeqCst)
    }

    fn fail_exports(&self, n: u32) {
        self.state.fail_exports.store(n, Ordering::SeqCst);
    }

    fn destroyed(&self) -> usize {
        lock(&self.state.destroyed).len()
    }

    /// Cut every open connection.
    fn cut(&self) {
        for relay in std::mem::take(&mut *lock(&self.state.relays)) {
            relay.abort();
        }
    }
}

#[async_trait]
impl RuntimeBackend for SyncBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Vercel
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            supports_sync: true,
            supports_host_dir_mounts: false,
            ..FakeBackend::new().caps
        }
    }

    fn enforces_network_policy(&self, _network: &NetworkConfig) -> bool {
        true
    }

    async fn spawn(&self, spec: &ResolvedSpec) -> crate::Result<Box<dyn SandboxHandle>> {
        self.state.spawned.fetch_add(1, Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        let mut roots = Vec::new();
        for m in spec.mounts.iter().chain(&spec.host_mounts) {
            assert!(m.sync.is_some(), "every mount reaches this backend synced");
            let at = guest_dir(&root, &m.guest_path);
            fs::create_dir_all(&at).unwrap();
            if self.state.prefill.load(Ordering::SeqCst) {
                fs::write(at.join("already-here"), "x").unwrap();
            }
            roots.push(at);
        }
        let sock = base.join("crabd.sock");
        let mut config = ServerConfig::new(ListenAddr::Unix(sock.clone()));
        config.shutdown_grace = Duration::from_millis(200);
        config.sync.roots = roots;
        config.sync.linger = Duration::from_millis(100);
        let server = Server::bind(config, Arc::new(ToolContext::new(&base)))
            .await
            .unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        lock(&self.state.guests).insert(
            spec.id,
            Guest {
                root: root.clone(),
                _stop: stop,
                _dir: dir,
            },
        );
        Ok(Box::new(Handle {
            id: spec.id,
            connector: Arc::new(Relay {
                sock,
                root,
                state: Arc::clone(&self.state),
            }),
            timings: spec.timings.clone(),
            backend: self.clone(),
        }))
    }
}

struct Handle {
    id: SandboxId,
    connector: Arc<dyn Connector>,
    timings: LifecycleTimings,
    backend: SyncBackend,
}

#[derive(Debug)]
struct Probe(Arc<State>);

#[async_trait]
impl StatusProbe for Probe {
    async fn status(&self) -> crate::Result<BackendStatus> {
        Ok(*lock(&self.0.status))
    }
}

#[async_trait]
impl SandboxHandle for Handle {
    fn id(&self) -> SandboxId {
        self.id
    }

    fn connector(&self) -> Arc<dyn Connector> {
        self.connector.clone()
    }

    fn published_ports(&self) -> Vec<PublishedPort> {
        Vec::new()
    }

    fn timings(&self) -> LifecycleTimings {
        self.timings.clone()
    }

    fn reconnect(&self) -> Option<Reconnect> {
        Some(Reconnect {
            policy: self.backend.reconnect?,
            probe: Arc::new(Probe(Arc::clone(&self.backend.state))),
        })
    }

    async fn seal_read_only(&self, guest_paths: &[PathBuf]) -> crate::Result<()> {
        lock(&self.backend.state.sealed).extend(guest_paths.iter().cloned());
        Ok(())
    }

    async fn destroy(self: Box<Self>) -> crate::Result<()> {
        lock(&self.backend.state.guests).remove(&self.id);
        lock(&self.backend.state.destroyed).push(self.id);
        Ok(())
    }
}

/// The connector of one sandbox: a relay to its `crabd`.
#[derive(Debug)]
struct Relay {
    sock: PathBuf,
    root: PathBuf,
    state: Arc<State>,
}

#[async_trait]
impl Connector for Relay {
    async fn connect(&self) -> io::Result<BoxedStream> {
        if self.state.refusing.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the sandbox is gone",
            ));
        }
        let upstream = UnixStream::connect(&self.sock).await?;
        let (near, far) = tokio::io::duplex(1 << 16);
        let task = tokio::spawn(relay(
            far,
            upstream,
            self.root.clone(),
            Arc::clone(&self.state),
        ));
        lock(&self.state.relays).push(task.abort_handle());
        Ok(Box::new(near))
    }
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Option<Vec<u8>> {
    let mut header = [0u8; HEADER_LEN];
    r.read_exact(&mut header).await.ok()?;
    let mut payload = vec![0u8; parse_header(header).ok()?];
    r.read_exact(&mut payload).await.ok()?;
    Some(payload)
}

fn take_one(n: &AtomicU32) -> bool {
    let mut cur = n.load(Ordering::SeqCst);
    while cur > 0 {
        match n.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => cur = now,
        }
    }
    false
}

async fn relay(
    mut far: tokio::io::DuplexStream,
    mut upstream: UnixStream,
    root: PathBuf,
    state: Arc<State>,
) {
    let Some(first) = read_frame(&mut far).await else {
        return;
    };
    let mut request: Value = serde_json::from_slice(&first).unwrap();
    let method = request["method"].as_str().unwrap_or_default().to_owned();
    if method.starts_with("workspace.") {
        let guest = PathBuf::from(request["params"]["guest_path"].as_str().unwrap());
        if method == METHOD_WORKSPACE_EXPORT {
            state.exports.fetch_add(1, Ordering::SeqCst);
            let mut gate = state.gate.subscribe();
            let _ = gate.wait_for(|open| *open).await;
            if take_one(&state.fail_exports) || lock(&state.fail_export_of).as_ref() == Some(&guest)
            {
                return;
            }
            let hostile = lock(&state.hostile).clone();
            if let Some(bytes) = hostile {
                let ack = json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": { "format": sandcrab_protocol::init::archive::FORMAT, "entries": 1, "bytes": 0 },
                });
                let _ = far.write_all(&encode_frame(&ack).unwrap()).await;
                let _ = far.write_all(&bytes).await;
                let _ = far.flush().await;
                return;
            }
        } else {
            state.imports.fetch_add(1, Ordering::SeqCst);
        }
        request["params"]["guest_path"] = json!(guest_dir(&root, &guest));
    }
    if upstream
        .write_all(&encode_frame(&request).unwrap())
        .await
        .is_err()
    {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut far, &mut upstream).await;
}

// ---------------------------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------------------------

struct Env {
    tmp: tempfile::TempDir,
    workspaces: WorkspaceRegistry,
    templates: TemplateRegistry,
    /// A registered `HostDir` workspace, `proj`.
    project: PathBuf,
    /// A `ManagedDir` workspace, `managed`.
    managed: PathBuf,
    /// A directory host mounts are allowed in.
    shared: PathBuf,
}

fn env() -> Env {
    // What comes back from a guest is created under the default umask of the unpacker
    // (022: no group or world write). The fixtures are made the same way, whatever the
    // umask of the shell that runs the tests, so trees compare equal.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let tdir = base.join("templates/base");
    fs::create_dir_all(&tdir).unwrap();
    fs::write(tdir.join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::write(
        tdir.join("sandcrab.toml"),
        "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\n\
         [resources]\nvcpu = 1\nmemory_mb = 512\ndisk_mb = 2048\n",
    )
    .unwrap();
    let templates = TemplateRegistry::load(&[base.join("templates")]).unwrap();
    let workspaces = WorkspaceRegistry::open(base.join("state")).unwrap();
    let project = base.join("project");
    fs::create_dir_all(&project).unwrap();
    workspaces.register_host_dir("proj", &project).unwrap();
    let managed = workspaces
        .create("managed")
        .unwrap()
        .backing
        .path()
        .to_path_buf();
    let shared = base.join("shared");
    fs::create_dir_all(&shared).unwrap();
    Env {
        tmp,
        workspaces,
        templates,
        project,
        managed,
        shared,
    }
}

fn quick() -> ManagerConfig {
    ManagerConfig {
        ready_timeout: Duration::from_secs(5),
        reaper_interval: Duration::from_millis(50),
        template_pins: Some(PinStore::open("/nonexistent/sandcrab-test-pins")),
        ..ManagerConfig::default()
    }
}

fn manager_with(
    env: &Env,
    backend: Arc<dyn RuntimeBackend>,
    tweak: impl FnOnce(&mut ManagerConfig),
) -> SandboxManager {
    let mut config = quick();
    config.mount_policy = Some(
        MountPolicy::new(
            vec![MountRoot {
                path: env.shared.clone(),
                max_mode: MountMode::ReadWrite,
            }],
            Vec::new(),
        )
        .unwrap(),
    );
    config.sync.base_deadline = Duration::from_secs(20);
    tweak(&mut config);
    SandboxManager::new(
        backend,
        env.workspaces.clone(),
        env.templates.clone(),
        config,
    )
    .unwrap()
}

fn manager(env: &Env, backend: &SyncBackend) -> SandboxManager {
    manager_with(env, Arc::new(backend.clone()), |_| {})
}

fn base() -> SandboxConfig {
    SandboxConfig::from_template("base")
}

fn write(path: impl AsRef<Path>, content: &str, mode: u32) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A tree with what a sync has to carry: modes, symlinks (one dangling), empty and nested
/// directories.
fn populate(root: &Path) {
    write(root.join("a.txt"), "alpha", 0o644);
    write(root.join("bin/run.sh"), "#!/bin/sh\necho hi\n", 0o755);
    write(root.join("secret"), "s3", 0o600);
    write(root.join("deep/nested/file"), "deep", 0o644);
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(root.join("private")).unwrap();
    fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0o700)).unwrap();
    symlink("a.txt", root.join("link")).unwrap();
    symlink("nowhere", root.join("dangling")).unwrap();
}

/// Everything below `root`: path → kind, mode and content.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let md = fs::symlink_metadata(&path).unwrap();
            let mode = md.permissions().mode() & 0o7777;
            if md.file_type().is_symlink() {
                let to = fs::read_link(&path).unwrap();
                out.insert(rel, format!("link -> {}", to.display()));
            } else if md.is_dir() {
                out.insert(rel, format!("dir {mode:o}"));
                walk(root, &path, out);
            } else {
                let content = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                out.insert(rel, format!("file {mode:o} {content}"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut all: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    all.sort();
    all
}

/// No staging directory is left: not in the staging root, not beside a managed workspace.
fn assert_no_staging(env: &Env) {
    let root = env.workspaces.state_root().join("sync-staging");
    assert!(
        !root.exists() || names(&root).is_empty(),
        "staging left behind: {:?}",
        names(&root)
    );
    let beside = names(env.managed.parent().unwrap());
    assert!(
        beside.iter().all(|n| !n.starts_with(".sc-")),
        "staging left beside the workspace: {beside:?}"
    );
}

fn state_of(env: &Env, name: &str) -> WorkspaceState {
    env.workspaces.get(&name.into()).unwrap().state
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn status_of(report: &SyncReport) -> Vec<(String, SyncStatus)> {
    report
        .mounts
        .iter()
        .map(|m| (m.guest_path.display().to_string(), m.status))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn sync_rw_workspace_round_trips_modes_symlinks_and_empty_dirs() {
    let env = env();
    populate(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let before = tree(&env.managed);
    let generation = env.workspaces.get(&"managed".into()).unwrap().generation;

    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    let guest = backend.guest(&sb, "/workspace");
    assert_eq!(tree(&guest), before, "the sandbox got the host tree");
    assert_eq!(backend.state.imports.load(Ordering::SeqCst), 1);
    let synced = sb.synced_mounts();
    assert_eq!(synced.len(), 1);
    assert_eq!(synced[0].guest_path, Path::new("/workspace"));
    assert_eq!(synced[0].workspace.as_deref(), Some("managed"));
    assert_eq!(tree(&env.managed), before, "the copy in only read the host");

    // Work in the sandbox: new, changed and removed entries of every kind.
    write(guest.join("a.txt"), "alpha, edited", 0o644);
    write(guest.join("out/tool"), "#!/bin/sh\n", 0o755);
    fs::remove_file(guest.join("secret")).unwrap();
    fs::remove_dir_all(guest.join("deep")).unwrap();
    fs::create_dir(guest.join("empty/also-empty")).unwrap();
    fs::remove_file(guest.join("link")).unwrap();
    symlink("out/tool", guest.join("link")).unwrap();
    let wanted = tree(&guest);
    assert_ne!(wanted, before);

    // On demand.
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(report.mounts.len(), 1);
    assert_eq!(report.mounts[0].host_path, env.managed);
    assert_eq!(report.mounts[0].files, 3, "a.txt, bin/run.sh, out/tool");
    assert_eq!(tree(&env.managed), wanted);
    assert_no_staging(&env);
    let after_sync = env.workspaces.get(&"managed".into()).unwrap().generation;
    assert!(
        after_sync > generation,
        "a committed copy back is a new generation"
    );
    assert!(!sb.is_destroyed());

    // And once more at destroy.
    write(guest.join("late"), "written after the sync", 0o644);
    let wanted = tree(&guest);
    sb.destroy().await.unwrap();
    assert_eq!(tree(&env.managed), wanted);
    assert_eq!(backend.exports(), 2);
    assert!(sb.mounts_lost().is_empty());
    assert!(mgr.take_lost_mounts().is_empty());
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
    assert_eq!(backend.destroyed(), 1);
    assert_no_staging(&env);
}

#[tokio::test]
async fn sync_host_dir_workspace_is_mirrored_and_keeps_what_is_ignored() {
    let env = env();
    write(env.project.join("src/a.rs"), "a", 0o644);
    write(env.project.join("target/big.o"), "host build output", 0o644);
    write(env.project.join("debug.log"), "host log", 0o644);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let mut config = base();
    config.mounts.push(WorkspaceMount {
        workspace: WorkspaceRef::parse("proj"),
        guest_path: "/workspace".into(),
        mode: MountMode::ReadWrite,
        sync: Some(SyncSpec::ignoring(["target/", "*.log"])),
    });
    let sb = mgr.spawn(config).await.unwrap();
    let guest = backend.guest(&sb, "/workspace");
    assert_eq!(names(&guest), ["src"], "ignored paths are not copied in");
    assert_eq!(sb.synced_mounts()[0].ignore, ["target/", "*.log"]);

    write(guest.join("src/b.rs"), "b", 0o644);
    fs::remove_file(guest.join("src/a.rs")).unwrap();
    write(guest.join("target/guest.o"), "guest build output", 0o644);
    write(guest.join("guest.log"), "guest log", 0o644);
    sb.destroy().await.unwrap();

    // The host directory itself is kept (a `HostDir` is mirrored in place).
    let host = tree(&env.project);
    let paths: Vec<&str> = host.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        ["debug.log", "src", "src/b.rs", "target", "target/big.o"],
        "ignored paths are neither copied back nor deleted on the host"
    );
    assert_eq!(state_of(&env, "proj"), WorkspaceState::Idle);
    assert_no_staging(&env);
}

#[tokio::test]
async fn sync_read_only_mount_is_sealed_and_never_written_back() {
    let env = env();
    populate(&env.project);
    write(env.managed.join("work"), "w", 0o644);
    let reference = tree(&env.project);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("proj", "/ref", MountMode::ReadOnly).mount(
            "managed",
            "/workspace",
            MountMode::ReadWrite,
        ))
        .await
        .unwrap();
    assert_eq!(tree(&backend.guest(&sb, "/ref")), reference, "copied in");
    assert_eq!(
        *lock(&backend.state.sealed),
        [PathBuf::from("/ref")],
        "the backend is asked to seal exactly the read-only mount"
    );

    // Whatever happens to it in the sandbox stays there.
    write(backend.guest(&sb, "/ref").join("a.txt"), "tampered", 0o644);
    write(backend.guest(&sb, "/ref").join("new"), "new", 0o644);

    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert_eq!(
        status_of(&report),
        [("/workspace".to_owned(), SyncStatus::Synced)]
    );
    let named = SyncOutOptions {
        mounts: Some(vec!["/ref".into()]),
        ..SyncOutOptions::default()
    };
    let err = sb.sync_out(named).await.unwrap_err();
    assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err:?}");
    let unknown = SyncOutOptions {
        mounts: Some(vec!["/nope".into()]),
        ..SyncOutOptions::default()
    };
    let err = sb.sync_out(unknown).await.unwrap_err();
    assert!(matches!(err, SandboxError::NotFound { .. }), "{err:?}");

    sb.destroy().await.unwrap();
    assert_eq!(tree(&env.project), reference, "never written back");
    assert_eq!(
        backend.exports(),
        2,
        "only the read-write mount is exported"
    );
    assert_eq!(state_of(&env, "proj"), WorkspaceState::Idle);
}

// ---------------------------------------------------------------------------------------------
// Delivery is decided by name
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn sync_adhoc_mount_without_delivery_synced_is_refused() {
    let env = env();
    write(env.shared.join("f"), "f", 0o644);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let err = mgr
        .spawn(base().host_mount(&env.shared, MountMode::ReadWrite))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, SandboxError::PolicyUnenforceable(_)),
        "{err:?}"
    );
    assert!(err.to_string().contains("delivery: synced"), "{err}");
    assert_eq!(backend.state.spawned.load(Ordering::SeqCst), 0);

    // Asked for by name, it is delivered.
    let sb = mgr
        .spawn(base().synced_host_mount(&env.shared, MountMode::ReadWrite, [] as [&str; 0]))
        .await
        .unwrap();
    assert_eq!(names(&backend.guest(&sb, &env.shared)), ["f"]);
    let info = sb.info();
    assert_eq!(info.host_mounts.len(), 1);
    assert_eq!(info.host_mounts[0].delivery, crate::MountDelivery::Synced);
    sb.destroy().await.unwrap();
}

#[tokio::test]
async fn sync_is_refused_on_a_backend_that_does_not_sync() {
    let env = env();
    // Shares directories live, like Docker: a copy is never substituted, in either direction.
    let backend = FakeBackend::shared_kernel();
    let mgr = manager_with(&env, Arc::new(backend.clone()), |_| {});
    let err = mgr
        .spawn(base().synced_host_mount(&env.shared, MountMode::ReadWrite, [] as [&str; 0]))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, SandboxError::PolicyUnenforceable(_)),
        "{err:?}"
    );
    let mut config = base();
    config.mounts.push(WorkspaceMount {
        workspace: WorkspaceRef::parse("proj"),
        guest_path: "/workspace".into(),
        mode: MountMode::ReadWrite,
        sync: Some(SyncSpec::ignoring(["target/"])),
    });
    let err = mgr.spawn(config).await.err().unwrap();
    assert!(
        matches!(err, SandboxError::PolicyUnenforceable(_)),
        "{err:?}"
    );
    assert!(backend.events().is_empty(), "nothing was created");

    // A plain mount is live there, as before.
    let sb = mgr
        .spawn(base().mount("proj", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    assert_eq!(backend.last_spec().unwrap().mounts[0].sync, None);
    assert!(sb.synced_mounts().is_empty());
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.mounts.is_empty());
    sb.destroy().await.unwrap();
}

#[tokio::test]
async fn sync_needs_a_crabd_that_serves_it() {
    let env = env();
    write(env.project.join("f"), "f", 0o644);
    // The mock `crabd` does not list `workspace.sync` in its features.
    let mut backend = FakeBackend::new();
    backend.caps.supports_sync = true;
    let mgr = manager_with(&env, Arc::new(backend.clone()), |_| {});
    let err = mgr
        .spawn(base().mount("proj", "/workspace", MountMode::ReadWrite))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, SandboxError::PolicyUnenforceable(_)),
        "{err:?}"
    );
    assert!(
        matches!(backend.events()[..], [FakeEvent::Spawned(a), FakeEvent::Destroyed(b)] if a == b),
        "{:?}",
        backend.events()
    );
    assert_eq!(state_of(&env, "proj"), WorkspaceState::Idle);
    assert!(mgr.list_active().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Partial failure, one test per row of the design's table
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn sync_in_failure_fails_the_spawn_and_only_read_the_host() {
    let env = env();
    populate(&env.managed);
    let before = tree(&env.managed);
    let backend = SyncBackend::new();
    backend.state.prefill.store(true, Ordering::SeqCst);
    let mgr = manager(&env, &backend);
    let err = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert!(err.to_string().contains("/workspace"), "{err}");
    assert_eq!(backend.destroyed(), 1, "the sandbox is destroyed");
    assert!(mgr.list_active().is_empty());
    assert_eq!(tree(&env.managed), before);
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
    assert!(mgr.take_lost_mounts().is_empty(), "nothing was lost");
}

#[tokio::test]
async fn sync_in_over_a_limit_is_refused_before_a_sandbox_exists() {
    let env = env();
    populate(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager_with(&env, Arc::new(backend.clone()), |c| {
        c.sync.limits.max_entries = 3;
    });
    let err = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, SandboxError::TooLarge(_)), "{err:?}");
    assert!(err.to_string().contains("managed"), "{err}");
    assert_eq!(backend.state.spawned.load(Ordering::SeqCst), 0);
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
}

#[tokio::test]
async fn sync_out_failure_on_demand_leaves_the_host_and_can_be_retried() {
    let env = env();
    populate(&env.managed);
    let before = tree(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    let guest = backend.guest(&sb, "/workspace");
    write(guest.join("new"), "n", 0o644);

    backend.fail_exports(1);
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert_eq!(
        status_of(&report),
        [("/workspace".to_owned(), SyncStatus::Failed)]
    );
    assert!(report.mounts[0].error.is_some());
    let err = report.into_result().unwrap_err();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert_eq!(tree(&env.managed), before, "host untouched");
    assert_no_staging(&env);
    assert!(!sb.is_destroyed(), "the sandbox is untouched too");

    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(tree(&env.managed), tree(&guest));
    sb.destroy().await.unwrap();
}

#[tokio::test]
async fn sync_failure_at_destroy_keeps_the_sandbox_until_it_works() {
    let env = env();
    populate(&env.managed);
    let before = tree(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    let guest = backend.guest(&sb, "/workspace");
    write(guest.join("only-copy"), "work", 0o644);
    let wanted = tree(&guest);

    backend.fail_exports(u32::MAX);
    let err = sb.destroy().await.unwrap_err();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert!(err.to_string().contains("/workspace"), "{err}");
    assert_eq!(backend.exports(), 3, "three attempts");
    assert!(
        !sb.is_destroyed(),
        "the sandbox stays: it holds the only copy"
    );
    assert_eq!(mgr.list_active().len(), 1);
    assert_eq!(backend.destroyed(), 0);
    assert_eq!(tree(&env.managed), before);
    assert_eq!(tree(&guest), wanted, "the work is still in the sandbox");
    assert!(sb.mounts_lost().is_empty());
    assert_no_staging(&env);

    // The fault goes away: the same destroy now completes, with the work on the host.
    backend.fail_exports(0);
    sb.destroy().await.unwrap();
    assert_eq!(tree(&env.managed), wanted);
    assert!(sb.is_destroyed());
    assert!(mgr.list_active().is_empty());
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
}

#[tokio::test]
async fn sync_skip_destroys_a_sandbox_whose_copy_back_fails() {
    let env = env();
    populate(&env.managed);
    let before = tree(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    write(backend.guest(&sb, "/workspace").join("x"), "x", 0o644);
    backend.fail_exports(u32::MAX);
    assert!(sb.destroy().await.is_err());
    let tried = backend.exports();

    sb.destroy_with(DestroyOptions::skip_sync()).await.unwrap();
    assert_eq!(backend.exports(), tried, "nothing is exported");
    assert!(sb.is_destroyed());
    assert_eq!(backend.destroyed(), 1);
    assert_eq!(tree(&env.managed), before);
    // Discarded on request is not lost, and the workspace is as it was.
    assert!(sb.mounts_lost().is_empty());
    assert!(mgr.take_lost_mounts().is_empty());
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
}

#[tokio::test]
async fn sync_failure_at_ttl_expiry_destroys_and_reports_the_mounts_lost() {
    let env = env();
    populate(&env.managed);
    write(env.shared.join("f"), "f", 0o644);
    let (managed, shared) = (tree(&env.managed), tree(&env.shared));
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(
            base()
                .mount("managed", "/workspace", MountMode::ReadWrite)
                .synced_host_mount(&env.shared, MountMode::ReadWrite, [] as [&str; 0])
                .ttl(Some(Duration::from_secs(1))),
        )
        .await
        .unwrap();
    write(backend.guest(&sb, "/workspace").join("x"), "x", 0o644);
    backend.fail_exports(u32::MAX);

    wait_until("the reaper", || backend.destroyed() == 1).await;
    wait_until("the sandbox to leave", || mgr.list_active().is_empty()).await;
    assert!(sb.is_destroyed());
    assert_eq!(
        backend.exports(),
        4,
        "two attempts for each of the two mounts"
    );
    let lost = sb.mounts_lost();
    assert_eq!(
        lost,
        [
            LostMount {
                guest_path: "/workspace".into(),
                host_path: env.managed.clone(),
                workspace: Some("managed".into()),
            },
            LostMount {
                guest_path: env.shared.clone(),
                host_path: env.shared.clone(),
                workspace: None,
            },
        ]
    );
    assert_eq!(mgr.take_lost_mounts(), [(sb.id(), lost)]);
    assert!(mgr.take_lost_mounts().is_empty(), "taken once");
    assert_eq!(state_of(&env, "managed"), WorkspaceState::DirtySession);
    assert_eq!(tree(&env.managed), managed);
    assert_eq!(tree(&env.shared), shared);
    assert_no_staging(&env);
}

#[tokio::test]
async fn sync_ttl_expiry_copies_back_when_it_can() {
    let env = env();
    populate(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(
            base()
                .mount("managed", "/workspace", MountMode::ReadWrite)
                .ttl(Some(Duration::from_secs(1))),
        )
        .await
        .unwrap();
    let guest = backend.guest(&sb, "/workspace");
    write(guest.join("x"), "x", 0o644);
    let wanted = tree(&guest);
    wait_until("the reaper", || backend.destroyed() == 1).await;
    wait_until("the sandbox to leave", || mgr.list_active().is_empty()).await;
    assert_eq!(tree(&env.managed), wanted);
    assert!(sb.mounts_lost().is_empty());
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);
}

#[tokio::test]
async fn sync_backend_exit_lists_the_mounts_lost_and_leaves_the_host() {
    let env = env();
    populate(&env.managed);
    populate(&env.project);
    let before = tree(&env.managed);
    let backend = SyncBackend::reconnecting();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(
            base()
                .mount("managed", "/workspace", MountMode::ReadWrite)
                .mount("proj", "/ref", MountMode::ReadOnly),
        )
        .await
        .unwrap();
    write(backend.guest(&sb, "/workspace").join("x"), "x", 0o644);

    // The provider stopped the session.
    *lock(&backend.state.status) = BackendStatus::Exited;
    backend.state.refusing.store(true, Ordering::SeqCst);
    backend.cut();
    wait_until("the drop to be seen", || {
        sb.control_health() == ControlHealth::Disconnected
    })
    .await;
    let _ = sb.call_tool(bash("x")).await.unwrap_err();
    assert!(sb.is_destroyed() && sb.backend_exited());
    assert_eq!(mgr.take_backend_exits(), [sb.id()]);
    let lost = sb.mounts_lost();
    assert_eq!(lost.len(), 1, "only the read-write mount: {lost:?}");
    assert_eq!(lost[0].guest_path, Path::new("/workspace"));
    assert_eq!(lost[0].workspace.as_deref(), Some("managed"));
    assert_eq!(mgr.take_lost_mounts(), [(sb.id(), lost)]);
    assert_eq!(backend.exports(), 0, "there was nothing to copy from");

    sb.destroy().await.unwrap();
    assert_eq!(tree(&env.managed), before, "the host copy is intact");
    assert_eq!(backend.destroyed(), 1);
}

#[tokio::test]
async fn sync_destroy_of_a_sandbox_whose_backend_is_gone_is_a_backend_exit() {
    let env = env();
    populate(&env.managed);
    let before = tree(&env.managed);
    let backend = SyncBackend::reconnecting();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    // The control connection has not noticed yet; the copy back is what finds out.
    *lock(&backend.state.status) = BackendStatus::Exited;
    backend.fail_exports(u32::MAX);
    sb.destroy().await.unwrap();
    assert!(sb.is_destroyed() && sb.backend_exited());
    assert_eq!(sb.mounts_lost().len(), 1);
    assert_eq!(mgr.take_backend_exits(), [sb.id()]);
    assert_eq!(tree(&env.managed), before);
    assert!(mgr.list_active().is_empty());
}

#[tokio::test]
async fn sync_one_mount_failing_does_not_undo_the_others() {
    let env = env();
    populate(&env.managed);
    let second = env
        .workspaces
        .create("second")
        .unwrap()
        .backing
        .path()
        .to_path_buf();
    write(second.join("b"), "b", 0o644);
    let second_before = tree(&second);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/a", MountMode::ReadWrite).mount(
            "second",
            "/b",
            MountMode::ReadWrite,
        ))
        .await
        .unwrap();
    write(backend.guest(&sb, "/a").join("new"), "a", 0o644);
    write(backend.guest(&sb, "/b").join("new"), "b", 0o644);
    *lock(&backend.state.fail_export_of) = Some("/b".into());

    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert_eq!(
        status_of(&report),
        [
            ("/a".to_owned(), SyncStatus::Synced),
            ("/b".to_owned(), SyncStatus::Failed)
        ]
    );
    assert_eq!(tree(&env.managed), tree(&backend.guest(&sb, "/a")));
    assert_eq!(tree(&second), second_before);

    // The destroy names the one that is still only in the sandbox, and keeps the sandbox.
    let err = sb.destroy().await.unwrap_err();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert!(err.to_string().contains("`/b`"), "{err}");
    assert!(!err.to_string().contains("`/a`"), "{err}");
    assert!(!sb.is_destroyed());

    *lock(&backend.state.fail_export_of) = None;
    let wanted = tree(&backend.guest(&sb, "/b"));
    sb.destroy().await.unwrap();
    assert_eq!(tree(&second), wanted);
    assert_eq!(state_of(&env, "second"), WorkspaceState::Idle);
}

#[tokio::test]
async fn sync_of_an_adhoc_mount_whose_host_tree_changed_is_a_conflict() {
    let env = env();
    populate(&env.shared);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().synced_host_mount(&env.shared, MountMode::ReadWrite, [] as [&str; 0]))
        .await
        .unwrap();
    let guest = backend.guest(&sb, &env.shared);
    write(guest.join("from-guest"), "g", 0o644);

    // The host directory has no lease: someone edits it while the sandbox runs.
    write(env.shared.join("from-host"), "h", 0o644);
    let host = tree(&env.shared);
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert_eq!(report.mounts[0].status, SyncStatus::Conflict, "{report:?}");
    assert_eq!(tree(&env.shared), host, "refused: the host edit is kept");
    assert_eq!(
        backend.exports(),
        0,
        "refused before anything is transferred"
    );

    // The destroy is refused the same way, without retries.
    let err = sb.destroy().await.unwrap_err();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert!(!sb.is_destroyed());
    assert_eq!(backend.exports(), 0);

    // Forced: the sandbox's tree replaces the host's.
    let forced = SyncOutOptions {
        on_conflict: OnConflict::Overwrite,
        ..SyncOutOptions::default()
    };
    let report = sb.sync_out(forced).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(tree(&env.shared), tree(&guest));
    assert!(!env.shared.join("from-host").exists());

    // What was just committed is the new baseline.
    write(guest.join("more"), "m", 0o644);
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    let wanted = tree(&guest);
    sb.destroy().await.unwrap();
    assert_eq!(tree(&env.shared), wanted);
    assert_no_staging(&env);
}

#[tokio::test]
async fn sync_while_one_runs_for_the_sandbox_is_a_conflict() {
    let env = env();
    populate(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    write(backend.guest(&sb, "/workspace").join("x"), "x", 0o644);

    backend.state.gate.send_replace(false);
    let first = {
        let sb = sb.clone();
        tokio::spawn(async move { sb.sync_out(SyncOutOptions::default()).await })
    };
    wait_until("the first sync to be under way", || backend.exports() == 1).await;
    let err = sb.sync_out(SyncOutOptions::default()).await.unwrap_err();
    assert!(matches!(err, SandboxError::SyncConflict(_)), "{err:?}");
    assert_eq!(backend.exports(), 1);

    backend.state.gate.send_replace(true);
    let report = first.await.unwrap().unwrap();
    assert!(report.all_synced(), "{report:?}");
    // Free again.
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    sb.destroy().await.unwrap();
}

#[tokio::test]
async fn sync_at_shutdown_copies_back_and_reports_what_it_could_not() {
    let env = env();
    populate(&env.managed);
    let backend = SyncBackend::new();
    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    let guest = backend.guest(&sb, "/workspace");
    write(guest.join("x"), "x", 0o644);
    let wanted = tree(&guest);
    mgr.shutdown().await.unwrap();
    assert_eq!(tree(&env.managed), wanted);
    assert_eq!(state_of(&env, "managed"), WorkspaceState::Idle);

    let mgr = manager(&env, &backend);
    let sb = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    write(backend.guest(&sb, "/workspace").join("y"), "y", 0o644);
    backend.fail_exports(u32::MAX);
    let err = mgr.shutdown().await.unwrap_err();
    assert!(err.to_string().contains("/workspace"), "{err}");
    assert!(sb.is_destroyed(), "a shutdown does not keep sandboxes");
    assert_eq!(sb.mounts_lost().len(), 1);
    assert_eq!(tree(&env.managed), wanted);
    assert_eq!(state_of(&env, "managed"), WorkspaceState::DirtySession);
}

// ---------------------------------------------------------------------------------------------
// A hostile guest
// ---------------------------------------------------------------------------------------------

/// One tar entry with the name and link name written as given: the `tar` crate's setters
/// refuse the paths these tests need.
fn entry(name: &str, kind: tar::EntryType, link: Option<&str>, data: &[u8]) -> Vec<u8> {
    let mut h = tar::Header::new_ustar();
    {
        let raw = h.as_old_mut();
        raw.name[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(link) = link {
            raw.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
    }
    h.set_entry_type(kind);
    h.set_mode(if kind == tar::EntryType::Directory {
        0o755
    } else {
        0o644
    });
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_size(data.len() as u64);
    h.set_cksum();
    let mut out = h.as_bytes().to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

fn file(name: &str, data: &str) -> Vec<u8> {
    entry(name, tar::EntryType::Regular, None, data.as_bytes())
}

fn dir(name: &str) -> Vec<u8> {
    entry(name, tar::EntryType::Directory, None, b"")
}

/// A complete tar archive of `entries`.
fn archive(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = entries.concat();
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn chunk(payload: &[u8]) -> Vec<u8> {
    let mut out = encode_chunk_header(payload.len()).unwrap().to_vec();
    out.extend_from_slice(payload);
    out
}

fn final_frame() -> Vec<u8> {
    encode_frame(&json!({ "jsonrpc": "2.0", "id": 1, "result": { "entries": 1, "bytes": 0 } }))
        .unwrap()
}

/// What a well-behaved guest sends after the ack for `tar`.
fn stream(tar: &[u8]) -> Vec<u8> {
    [chunk(tar), END_CHUNK.to_vec(), final_frame()].concat()
}

#[tokio::test]
async fn sync_hostile_archives_leave_the_host_untouched() {
    let env = env();
    populate(&env.managed);
    populate(&env.project);
    let outside = fs::canonicalize(env.tmp.path()).unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    write(outside.join("victim"), "untouched", 0o644);
    let out = outside.display().to_string();

    let backend = SyncBackend::new();
    // Crafted archives are sent as they are.
    let mgr = manager_with(&env, Arc::new(backend.clone()), |c| {
        c.sync.compression = SyncCompression::None;
        c.sync.limits.max_file_bytes = 1024;
    });
    let sb = mgr
        .spawn(
            base()
                .mount("managed", "/workspace", MountMode::ReadWrite)
                .mount("proj", "/proj", MountMode::ReadWrite),
        )
        .await
        .unwrap();
    let (managed, project) = (tree(&env.managed), tree(&env.project));
    let outside_before = tree(&outside);

    let good = archive(&[dir("d"), file("d/x", "x")]);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "a path with `..`",
            stream(&archive(&[file("../outside/evil", "evil")])),
        ),
        (
            "`..` inside a path",
            stream(&archive(&[dir("d"), file("d/../../outside/evil", "evil")])),
        ),
        (
            "an absolute path",
            stream(&archive(&[file(&format!("{out}/evil"), "evil")])),
        ),
        (
            "a hard link",
            stream(&archive(&[
                file("a", "a"),
                entry("b", tar::EntryType::Link, Some("a"), b""),
            ])),
        ),
        (
            "a hard link to a host file",
            stream(&archive(&[entry(
                "b",
                tar::EntryType::Link,
                Some(&format!("{out}/victim")),
                b"",
            )])),
        ),
        (
            "a symlinked parent",
            stream(&archive(&[
                entry("d", tar::EntryType::Symlink, Some(&out), b""),
                file("d/evil", "evil"),
            ])),
        ),
        (
            "a device",
            stream(&archive(&[entry("dev", tar::EntryType::Char, None, b"")])),
        ),
        (
            "a file over the limit",
            stream(&archive(&[file("big", &"x".repeat(4096))])),
        ),
        ("a stream cut inside the archive", chunk(&good[..700])),
        (
            "an archive without its end",
            [
                chunk(&good[..good.len() - 1024]),
                END_CHUNK.to_vec(),
                final_frame(),
            ]
            .concat(),
        ),
        ("no end chunk", chunk(&good)),
        (
            "no final frame",
            [chunk(&good), END_CHUNK.to_vec()].concat(),
        ),
        (
            "an error as the final frame",
            [
                chunk(&good),
                END_CHUNK.to_vec(),
                encode_frame(&json!({
                    "jsonrpc": "2.0", "id": 1,
                    "error": { "code": -32011, "message": "the tree changed" }
                }))
                .unwrap(),
            ]
            .concat(),
        ),
        (
            "an oversized chunk header",
            [vec![0xff, 0xff, 0xff, 0xff], good.clone()].concat(),
        ),
    ];
    for (what, bytes) in cases {
        *lock(&backend.state.hostile) = Some(bytes);
        let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
        assert_eq!(
            status_of(&report),
            [
                ("/workspace".to_owned(), SyncStatus::Failed),
                ("/proj".to_owned(), SyncStatus::Failed)
            ],
            "{what}: {report:?}"
        );
        assert_eq!(tree(&env.managed), managed, "{what}: managed workspace");
        assert_eq!(tree(&env.project), project, "{what}: host directory");
        assert_eq!(tree(&outside), outside_before, "{what}: outside the mounts");
        assert_no_staging(&env);
    }

    // The same path does commit an archive that is fine, so the cases above were refused
    // for what they carried.
    *lock(&backend.state.hostile) = Some(stream(&good));
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    let wanted = BTreeMap::from([
        ("d".to_owned(), "dir 755".to_owned()),
        ("d/x".to_owned(), "file 644 x".to_owned()),
    ]);
    assert_eq!(tree(&env.managed), wanted);
    assert_eq!(tree(&env.project), wanted);
    assert_eq!(tree(&outside), outside_before);
    assert_no_staging(&env);

    // A hostile guest at destroy: the sandbox stays, the host is as it was.
    *lock(&backend.state.hostile) = Some(stream(&archive(&[file("../outside/evil", "evil")])));
    let err = sb.destroy().await.unwrap_err();
    assert!(matches!(err, SandboxError::SyncFailed(_)), "{err:?}");
    assert_eq!(tree(&env.managed), wanted);
    assert_eq!(tree(&outside), outside_before);
    sb.destroy_with(DestroyOptions::skip_sync()).await.unwrap();
    assert_no_staging(&env);
}

// ---------------------------------------------------------------------------------------------
// The engine and its configuration
// ---------------------------------------------------------------------------------------------

#[test]
fn sync_deadline_is_thirty_seconds_plus_a_second_per_mib() {
    let config = SyncConfig::default();
    assert_eq!(config.deadline_for(0), Duration::from_secs(30));
    assert_eq!(config.deadline_for(512 * 1024), Duration::from_secs(30));
    assert_eq!(
        config.deadline_for(100 * 1024 * 1024),
        Duration::from_secs(130)
    );
    assert_eq!(config.max_concurrent, 8);
    assert_eq!(config.compression, SyncCompression::Gzip);
    assert_eq!((config.destroy_attempts, config.expiry_attempts), (3, 2));
}

#[test]
fn sync_config_refuses_zero_limits() {
    for broken in [
        SyncConfig {
            max_concurrent: 0,
            ..SyncConfig::default()
        },
        SyncConfig {
            destroy_attempts: 0,
            ..SyncConfig::default()
        },
        SyncConfig {
            limits: SyncLimits {
                max_entries: 0,
                ..SyncLimits::default()
            },
            ..SyncConfig::default()
        },
    ] {
        let err = SyncEngine::new(broken).unwrap_err();
        assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err:?}");
    }
}

#[tokio::test]
async fn sync_engine_runs_at_most_max_concurrent_at_once() {
    let env = env();
    populate(&env.managed);
    let second = env
        .workspaces
        .create("second")
        .unwrap()
        .backing
        .path()
        .to_path_buf();
    write(second.join("b"), "b", 0o644);
    let backend = SyncBackend::new();
    let mgr = manager_with(&env, Arc::new(backend.clone()), |c| {
        c.sync.max_concurrent = 1
    });
    let a = mgr
        .spawn(base().mount("managed", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();
    let b = mgr
        .spawn(base().mount("second", "/workspace", MountMode::ReadWrite))
        .await
        .unwrap();

    // Two sandboxes, one slot: the second export is not even opened while the first runs.
    backend.state.gate.send_replace(false);
    let first = {
        let a = a.clone();
        tokio::spawn(async move { a.sync_out(SyncOutOptions::default()).await })
    };
    wait_until("the first sync to be under way", || backend.exports() == 1).await;
    let second = {
        let b = b.clone();
        tokio::spawn(async move { b.sync_out(SyncOutOptions::default()).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(backend.exports(), 1, "the second waits for the slot");
    backend.state.gate.send_replace(true);
    assert!(first.await.unwrap().unwrap().all_synced());
    assert!(second.await.unwrap().unwrap().all_synced());
    assert_eq!(backend.exports(), 2);
    a.destroy().await.unwrap();
    b.destroy().await.unwrap();
}
