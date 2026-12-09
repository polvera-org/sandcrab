//! The backend end to end against the fake provider: `SandboxManager` on [`VercelBackend`],
//! the provider's REST calls answered by [`FakeProvider`], and every sandbox a real `crabd`
//! served in-process behind a real WebSocket ([`CrabdGuest`]). No credentials, no network
//! beyond loopback.
//!
//! The guest's filesystem is the test host's, so every guest path here lies inside the
//! test's temporary directory. An ad-hoc synced host mount has the same path on both sides
//! and so cannot be exercised this way; it is left to the live e2e.
//!
//! `process.open` needs a `crabd` binary for the supervisor: `$SANDCRAB_CRABD`, else
//! `target/<profile>/crabd`, built on first use when it is missing.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sandcrab_backend_vercel::api::{CreateSandbox, NetworkPolicy, Op};
use sandcrab_backend_vercel::reap::{TAG_INSTANCE, TAG_MANAGED};
use sandcrab_backend_vercel::testing::guest::CrabdGuest;
use sandcrab_backend_vercel::testing::{FakeProvider, Fault};
use sandcrab_backend_vercel::{
    CAPABILITIES, CrabdDelivery, ImageRef, InstanceId, TIMEOUT_MARGIN, TemplateImage,
    VercelBackend, VercelConfig, WsTiming,
};
use sandcrab_core::sync::SyncOutOptions;
use sandcrab_core::{
    BackendKind, ControlHealth, ManagerConfig, MountMode, MountPolicy, MountRoot, NetworkConfig,
    PinStore, ReconnectPolicy, ResourceOverrides, RuntimeBackend, Sandbox, SandboxConfig,
    SandboxError, SandboxId, SandboxManager, TemplateRegistry, WorkspaceRegistry,
};
use sandcrab_guest::ws::WsConfig;
use sandcrab_protocol::{BashParams, BashResult, ProcessOpenParams, ToolCall, ToolResult, codes};
use serde_json::json;
use sha2::{Digest, Sha256};

const IMAGE: &str =
    "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const INSTANCE: &str = "00112233aabbccdd";

/// What a test may change before the backend and the manager are built.
struct Setup {
    config: VercelConfig,
    guest: CrabdGuest,
    reconnect: ReconnectPolicy,
    ws: WsTiming,
    ready_timeout: Duration,
}

struct Env {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    guest: CrabdGuest,
    fake: FakeProvider,
    backend: VercelBackend,
    mgr: SandboxManager,
    /// The host directory of workspace `proj`.
    project: PathBuf,
    /// The host directory of workspace `docs`.
    docs: PathBuf,
}

fn write_template(dir: &Path, name: &str, workdir: &Path) {
    let d = dir.join(name);
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("Dockerfile"), "FROM scratch\n").unwrap();
    fs::write(
        d.join("sandcrab.toml"),
        format!(
            "[template]\nname = \"{name}\"\nversion = \"0.1.0\"\nimage = \"sandcrab/{name}:0.1.0\"\n\n\
             [resources]\nvcpu = 1\nmemory_mb = 2048\ndisk_mb = 2048\n\n\
             [workspace]\nworkdir = \"{}\"\n",
            workdir.display()
        ),
    )
    .unwrap();
}

impl Env {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(tweak: impl FnOnce(&mut Setup)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();

        // Upload mode with a stand-in file: the fake guest only checks that `crabd` was
        // uploaded and is executable; the daemon it starts is the in-process one.
        let crabd = base.join("host-crabd");
        fs::write(&crabd, b"stand-in for a static crabd\n").unwrap();
        let mut config = VercelConfig::new(FakeProvider::TEAM_ID, FakeProvider::PROJECT_ID);
        config.crabd = CrabdDelivery::Upload;
        config.crabd_sha256 = Some(sha256_hex(&fs::read(&crabd).unwrap()));
        config.crabd_path = Some(crabd);
        config
            .images
            .insert("base".into(), ImageRef::parse(IMAGE).unwrap().into());

        let mut setup = Setup {
            config,
            guest: CrabdGuest::new(),
            reconnect: ReconnectPolicy::new(
                Duration::from_millis(10),
                Duration::from_millis(50),
                Duration::from_secs(5),
            ),
            ws: WsTiming::default(),
            ready_timeout: Duration::from_secs(10),
        };
        tweak(&mut setup);

        let fake = FakeProvider::start_with(Arc::new(setup.guest.clone())).await;
        let backend = VercelBackend::with_parts(
            setup.config,
            fake.client_config(),
            InstanceId::parse(INSTANCE).unwrap(),
        )
        .unwrap()
        .with_reconnect_policy(setup.reconnect)
        .with_ws_timing(setup.ws)
        .with_ready_timeout(setup.ready_timeout);

        let workdir = base.join("guest/home");
        write_template(&base.join("templates"), "base", &workdir);
        write_template(&base.join("templates"), "noimage", &workdir);
        let templates = TemplateRegistry::load(&[base.join("templates")]).unwrap();
        let workspaces = WorkspaceRegistry::open(base.join("state")).unwrap();
        let project = base.join("project");
        let docs = base.join("docs");
        for dir in [&project, &docs] {
            fs::create_dir_all(dir).unwrap();
        }
        workspaces.register_host_dir("proj", &project).unwrap();
        workspaces.register_host_dir("docs", &docs).unwrap();
        fs::write(base.join("vol.img"), b"not really ext4").unwrap();
        workspaces
            .register_block_volume("vol", base.join("vol.img"))
            .unwrap();

        let manager = ManagerConfig {
            ready_timeout: Duration::from_secs(10),
            reaper_interval: Duration::from_millis(50),
            // Hermetic: never read the host's real pin store.
            template_pins: Some(PinStore::open("/nonexistent/sandcrab-test-pins")),
            mount_policy: Some(
                MountPolicy::new(
                    vec![MountRoot {
                        path: base.clone(),
                        max_mode: MountMode::ReadWrite,
                    }],
                    Vec::new(),
                )
                .unwrap(),
            ),
            ..ManagerConfig::default()
        };
        let mgr =
            SandboxManager::new(Arc::new(backend.clone()), workspaces, templates, manager).unwrap();
        Self {
            _tmp: tmp,
            base,
            guest: setup.guest,
            fake,
            backend,
            mgr,
            project,
            docs,
        }
    }

    fn config(&self) -> SandboxConfig {
        SandboxConfig::from_template("base").ttl(Some(Duration::from_secs(600)))
    }

    /// A directory "in the guest": a path inside the temporary directory.
    fn guest_path(&self, name: &str) -> PathBuf {
        self.base.join("guest").join(name)
    }

    fn name(&self, sb: &Sandbox) -> String {
        self.backend.sandbox_name(sb.id())
    }

    /// A spawn that must fail; nothing may be left at the provider afterwards.
    async fn spawn_fails(&self, config: SandboxConfig) -> SandboxError {
        let err = self.mgr.spawn(config).await.expect_err("the spawn fails");
        wait_until("the failed spawn's sandbox is gone", || {
            self.fake.sandboxes().is_empty()
        })
        .await;
        err
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn bash(sb: &Sandbox, command: &str) -> Result<BashResult, SandboxError> {
    let call = ToolCall::Bash(BashParams {
        command: command.into(),
        cwd: None,
        env: BTreeMap::default(),
        timeout_ms: None,
    });
    match sb.call_tool(call).await? {
        ToolResult::Bash(result) => Ok(result),
        other => panic!("not a bash result: {other:?}"),
    }
}

/// Calls until one succeeds: after a drop, the call that was in flight is lost by design.
async fn bash_eventually(sb: &Sandbox, command: &str) -> BashResult {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match bash(sb, command).await {
            Ok(result) => return result,
            Err(e) => assert!(Instant::now() < deadline, "no call succeeded: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `target/<profile>/crabd`, built when missing. The supervisor of `process.open`.
fn crabd_exe() -> PathBuf {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        if let Some(exe) = std::env::var_os("SANDCRAB_CRABD") {
            return PathBuf::from(exe);
        }
        // The test binary lies somewhere under `target/<profile>/`.
        let test_exe = std::env::current_exe().unwrap();
        let profile_dir = test_exe
            .ancestors()
            .find(|dir| {
                dir.file_name()
                    .is_some_and(|n| n == "debug" || n == "release")
            })
            .expect("the test binary is under target/<profile>/");
        let crabd = profile_dir.join("crabd");
        if !crabd.is_file() {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut build = std::process::Command::new(cargo);
            build
                .args(["build", "-p", "sandcrab-guest", "--bin", "crabd"])
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
            if profile_dir.file_name().is_some_and(|n| n == "release") {
                build.arg("--release");
            }
            let status = build.status().expect("cargo runs");
            assert!(
                status.success(),
                "building crabd for the process test failed"
            );
        }
        assert!(crabd.is_file(), "no crabd at {}", crabd.display());
        crabd
    })
    .clone()
}

// ---------------------------------------------------------------------------------------
// Spawn, tool call, destroy
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn spawn_tool_call_destroy() {
    let env = Env::start().await;
    assert_eq!(env.mgr.backend_kind(), BackendKind::Vercel);
    assert_eq!(env.mgr.backend_capabilities(), CAPABILITIES);

    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    assert_eq!(name, format!("sc-{INSTANCE}-{}", sb.id()));

    // At the provider: one sandbox, created with everything the design asks for.
    let at_provider = env.fake.sandbox(&name).expect("the sandbox exists");
    assert!(at_provider.running);
    assert_eq!(at_provider.requested_image.as_deref(), Some(IMAGE));
    assert_eq!(at_provider.ports, vec![7070]);
    assert_eq!(at_provider.vcpus, 1);
    assert_eq!(at_provider.region, "iad1");
    assert_eq!(
        Duration::from_millis(at_provider.timeout_ms),
        Duration::from_secs(600) + TIMEOUT_MARGIN
    );
    assert_eq!(at_provider.network_policy, json!({"mode": "deny-all"}));
    assert_eq!(at_provider.tags[TAG_MANAGED], "1");
    assert_eq!(at_provider.tags[TAG_INSTANCE], INSTANCE);

    // The bootstrap: one file write into an existing directory, one command, as root,
    // and nothing else through the provider's exec API.
    assert_eq!(env.fake.count(Op::Create), 1);
    assert_eq!(env.fake.count(Op::Mkdir), 0);
    assert_eq!(env.fake.count(Op::WriteFiles), 1);
    assert_eq!(at_provider.uploads.len(), 1);
    assert_eq!(at_provider.uploads[0].cwd, "/tmp");
    assert_eq!(at_provider.commands.len(), 1);
    let prepare = &at_provider.commands[0];
    assert!(prepare.sudo);
    assert_eq!(prepare.command, "/tmp/sandcrab-boot/crabd");
    assert_eq!(
        prepare.args,
        ["prepare", "--config", "/tmp/sandcrab-boot/prepare.json"]
    );
    let files = env.guest.files(&name);
    assert_eq!(files["/tmp/sandcrab-boot/auth-token"].mode, 0o600);
    assert_eq!(files["/tmp/sandcrab-boot/prepare.json"].mode, 0o600);
    assert_eq!(files["/tmp/sandcrab-boot/crabd"].mode, 0o755);

    // `crabd serve` runs as the second user, never as the provider's command user.
    let prepared = env.guest.prepared(&name).unwrap();
    let user = prepared.user.unwrap();
    assert_eq!((user.uid, user.gid), (1001, 1001));
    assert_eq!(prepared.listen, "0.0.0.0:7070");
    assert_eq!(prepared.default_cwd, env.guest_path("home"));
    assert!(prepared.sync_roots.is_empty());

    // Tools go through crabd, over the WebSocket.
    assert!(sb.hello().features.iter().any(|f| f == "workspace.sync"));
    let out = bash(&sb, "echo hello from $PWD").await.unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(
        out.stdout.trim(),
        format!("hello from {}", env.guest_path("home").display())
    );
    assert_eq!(
        at_provider.commands.len(),
        1,
        "a tool call is no provider command"
    );
    assert_eq!(env.fake.sandbox(&name).unwrap().commands.len(), 1);

    // Destroy: stop, then delete. Nothing stays listed.
    sb.destroy().await.unwrap();
    assert!(env.fake.sandboxes().is_empty());
    let ops: Vec<Op> = env.fake.requests().iter().filter_map(|r| r.op).collect();
    assert_eq!(
        ops,
        [
            Op::Create,
            Op::WriteFiles,
            Op::Command,
            Op::Stop,
            Op::Delete
        ],
        "five control-plane calls for a sandbox lifetime"
    );
    assert!(!env.guest.is_serving(&name));
}

#[tokio::test]
async fn a_process_runs_through_crabd() {
    let env = Env::start_with(|s| s.guest = s.guest.clone().with_crabd_exe(crabd_exe())).await;
    let sb = env.mgr.spawn(env.config()).await.unwrap();

    let params = ProcessOpenParams::new(
        "6f1c2a0e-3b4d-4c5e-8f90-123456789abc",
        vec![
            "sh".into(),
            "-c".into(),
            "echo from the process; exit 3".into(),
        ],
    );
    let mut process = sb.open_process(params).await.unwrap();
    let mut stdout = Vec::new();
    let exit = loop {
        match process.output().next().await.unwrap() {
            Some(sandcrab_core::ProcessEvent::Stdout(bytes)) => stdout.extend(bytes),
            Some(sandcrab_core::ProcessEvent::Stderr(_)) => {}
            Some(sandcrab_core::ProcessEvent::Exit(exit)) => break exit,
            None => panic!("the stream ended without an EXIT record"),
        }
    };
    assert_eq!(String::from_utf8_lossy(&stdout), "from the process\n");
    assert_eq!(exit.code, Some(3));

    // The process had its own connection; the control connection is still the first one.
    assert_eq!(bash(&sb, "echo ok").await.unwrap().stdout, "ok\n");
    sb.destroy().await.unwrap();
    assert!(env.fake.sandboxes().is_empty());
}

/// #87: `crabd prepare` clears its environment, so the image's `ENV` recorded in
/// `[vercel.images]` reaches commands only through the prepare config, under the caller's.
#[tokio::test]
async fn the_prepare_config_carries_the_image_env_under_the_caller_env() {
    let env = Env::start_with(|s| {
        s.config.images.insert(
            "base".into(),
            TemplateImage {
                image: ImageRef::parse(IMAGE).unwrap(),
                env: Some(
                    [
                        "PATH=/usr/local/bin:/usr/bin:/bin",
                        "HOME=/home/sandcrab",
                        "XDG_CACHE_HOME=/home/sandcrab/.cache",
                        "LANG=C.UTF-8",
                    ]
                    .map(String::from)
                    .to_vec(),
                ),
            },
        );
    })
    .await;
    let sb = env
        .mgr
        .spawn(env.config().env("LANG", "pt_BR.UTF-8").env("TOKEN", "t"))
        .await
        .unwrap();
    let prepared = env.guest.prepared(&env.name(&sb)).unwrap();
    let expected: BTreeMap<String, String> = [
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("HOME", "/home/sandcrab"),
        ("XDG_CACHE_HOME", "/home/sandcrab/.cache"),
        ("LANG", "pt_BR.UTF-8"),
        ("TOKEN", "t"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    assert_eq!(prepared.env, expected);
    sb.destroy().await.unwrap();

    // An entry with no ENV recorded: the caller's env alone.
    let env = Env::start().await;
    let sb = env.mgr.spawn(env.config().env("TOKEN", "t")).await.unwrap();
    let prepared = env.guest.prepared(&env.name(&sb)).unwrap();
    assert_eq!(
        prepared.env,
        BTreeMap::from([("TOKEN".to_owned(), "t".to_owned())])
    );
    sb.destroy().await.unwrap();
}

// ---------------------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------------------

/// With a guest root the sandbox has its own tree: a mount at the host's own path is two
/// directories, a process's `cwd` lands in the sandbox's, and only a sync moves anything.
#[tokio::test]
async fn a_guest_root_keeps_the_sandbox_tree_apart_from_the_host() {
    let root = tempfile::tempdir().unwrap();
    let env = Env::start_with(|s| {
        s.guest = s
            .guest
            .clone()
            .with_crabd_exe(crabd_exe())
            .with_guest_root(root.path());
    })
    .await;
    fs::write(env.project.join("a.txt"), "from the host\n").unwrap();
    // The same absolute path on both sides, as the server's ad-hoc mounts have.
    let config = env
        .config()
        .mount("proj", &env.project, MountMode::ReadWrite);
    let sb = env.mgr.spawn(config).await.unwrap();
    let name = env.name(&sb);

    // The prepare config names guest paths; the copy is in the sandbox's tree.
    let prepared = env.guest.prepared(&name).unwrap();
    assert_eq!(prepared.sync_roots, std::slice::from_ref(&env.project));
    let inside = env.guest.host_path(&name, &env.project);
    assert_ne!(inside, env.project);
    assert!(inside.starts_with(fs::canonicalize(root.path()).unwrap()));
    assert_eq!(
        fs::read_to_string(inside.join("a.txt")).unwrap(),
        "from the host\n"
    );

    // A process with the mount as its cwd writes into the sandbox's copy, not the host's.
    let mut params = ProcessOpenParams::new(
        "6f1c2a0e-3b4d-4c5e-8f90-123456789abd",
        vec![
            "sh".into(),
            "-c".into(),
            "echo from the sandbox > b.txt".into(),
        ],
    );
    params.cwd = Some(env.project.display().to_string());
    params.env.insert("PATH".into(), "/usr/bin:/bin".into());
    let mut process = sb.open_process(params).await.unwrap();
    let exit = loop {
        match process.output().next().await.unwrap() {
            Some(sandcrab_core::ProcessEvent::Exit(exit)) => break exit,
            Some(_) => {}
            None => panic!("the stream ended without an EXIT record"),
        }
    };
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert!(inside.join("b.txt").is_file());
    assert!(!env.project.join("b.txt").exists(), "not before a sync");

    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(
        fs::read_to_string(env.project.join("b.txt")).unwrap(),
        "from the sandbox\n"
    );

    sb.destroy().await.unwrap();
    assert!(!inside.exists(), "the sandbox's tree goes with it");
}

#[tokio::test]
async fn mounts_sync_in_and_out_and_read_only_ones_are_sealed() {
    let env = Env::start().await;
    fs::write(env.project.join("a.txt"), "from the host\n").unwrap();
    fs::create_dir(env.project.join("sub")).unwrap();
    fs::write(env.project.join("sub/b.txt"), "nested\n").unwrap();
    fs::write(env.docs.join("readme.md"), "read me\n").unwrap();
    let (ws, docs) = (env.guest_path("ws"), env.guest_path("docs"));

    let config = env.config().mount("proj", &ws, MountMode::ReadWrite).mount(
        "docs",
        &docs,
        MountMode::ReadOnly,
    );
    let sb = env.mgr.spawn(config).await.unwrap();
    let name = env.name(&sb);

    // One sync root per synced mount, handed to `crabd prepare`.
    let prepared = env.guest.prepared(&name).unwrap();
    assert_eq!(prepared.sync_roots, [ws.clone(), docs.clone()]);
    assert_eq!(prepared.default_cwd, ws, "the first read-write mount");

    // In: both trees are in the guest.
    assert_eq!(
        fs::read_to_string(ws.join("a.txt")).unwrap(),
        "from the host\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("sub/b.txt")).unwrap(),
        "nested\n"
    );
    assert_eq!(
        fs::read_to_string(docs.join("readme.md")).unwrap(),
        "read me\n"
    );

    // The read-only mount was sealed through the provider's command call, as root, after
    // the import. The read-write one was not.
    assert_eq!(env.guest.sealed(&name), [docs.display().to_string()]);
    let commands = env.fake.sandbox(&name).unwrap().commands;
    assert_eq!(commands.len(), 2);
    assert!(commands[1].sudo);
    assert_eq!(commands[1].command, "/tmp/sandcrab-boot/crabd");
    assert_eq!(
        commands[1].args,
        ["seal".to_owned(), docs.display().to_string()]
    );

    // Out, on demand: what a tool wrote reaches the host; the sandbox keeps running.
    let out = bash(&sb, "echo written in the sandbox > c.txt && rm a.txt")
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(report.mounts.len(), 1, "read-only mounts never sync out");
    assert_eq!(
        fs::read_to_string(env.project.join("c.txt")).unwrap(),
        "written in the sandbox\n"
    );
    assert!(!env.project.join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(env.project.join("sub/b.txt")).unwrap(),
        "nested\n"
    );

    // Out, at destroy.
    bash(&sb, "echo last words > d.txt").await.unwrap();
    sb.destroy().await.unwrap();
    assert_eq!(
        fs::read_to_string(env.project.join("d.txt")).unwrap(),
        "last words\n"
    );
    assert_eq!(
        fs::read_to_string(env.docs.join("readme.md")).unwrap(),
        "read me\n"
    );
    assert!(env.fake.sandboxes().is_empty());
    // Sync used no provider call: create, write, prepare, seal, stop, delete.
    assert_eq!(env.fake.requests().len(), 6);
}

// ---------------------------------------------------------------------------------------
// A failed spawn leaves nothing at the provider
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_failed_spawn_step_leaves_no_sandbox_at_the_provider() {
    let env = Env::start_with(|s| s.ready_timeout = Duration::from_millis(400)).await;
    let mut created = 0;
    let mut removed = |env: &Env, what: &str| {
        created += 1;
        assert_eq!(env.fake.count(Op::Create), created, "{what}: created");
        assert_eq!(env.fake.count(Op::Stop), created, "{what}: stopped");
        assert_eq!(env.fake.count(Op::Delete), created, "{what}: deleted");
    };

    // The file write fails.
    env.fake.fail_next_on(Op::WriteFiles, Fault::Server(503));
    let err = env.spawn_fails(env.config()).await;
    assert!(matches!(err, SandboxError::Unavailable(_)), "{err}");
    removed(&env, "file write");

    // The prepare command cannot be sent.
    env.fake.fail_next_on(Op::Command, Fault::DropConnection);
    let err = env.spawn_fails(env.config()).await;
    assert!(matches!(err, SandboxError::Unavailable(_)), "{err}");
    removed(&env, "command transport");

    // `crabd prepare` runs and fails: its output is in the error (risk R15).
    env.guest
        .fail_next_prepare("crabd serve ended before it listened; its log: boom");
    let err = env.spawn_fails(env.config()).await;
    match &err {
        SandboxError::Backend { backend, message } => {
            assert_eq!(backend, "vercel");
            assert!(
                message.contains("exited with 1") && message.contains("boom"),
                "{message}"
            );
        }
        other => panic!("{other}"),
    }
    removed(&env, "prepare");

    // The image has no sudo: the provider refuses the command.
    env.fake.set_has_sudo(false);
    let err = env.spawn_fails(env.config()).await;
    assert!(err.to_string().contains("sudo"), "{err}");
    env.fake.set_has_sudo(true);
    removed(&env, "no sudo");

    // The registry served other content than the pin.
    env.fake.set_reported_image(Some(format!(
        "team/sandcrab-base@sha256:{}",
        "9".repeat(64)
    )));
    let err = env.spawn_fails(env.config()).await;
    assert!(matches!(err, SandboxError::DigestMismatch { .. }), "{err}");
    env.fake.set_reported_image(None);
    removed(&env, "image digest");

    // `crabd` is started but never reachable on the port URL.
    env.guest.set_new_sandboxes_unreachable(true);
    let err = env.spawn_fails(env.config()).await;
    assert!(matches!(err, SandboxError::Timeout { .. }), "{err}");
    assert!(err.to_string().contains("HTTP 502"), "{err}");
    assert!(
        !err.to_string().contains("127.0.0.1"),
        "the port URL is in the error: {err}"
    );
    env.guest.set_new_sandboxes_unreachable(false);
    removed(&env, "readiness");

    // A sync root that is not empty in the guest: prepare refuses it.
    let ws = env.guest_path("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("already-here"), "x").unwrap();
    let err = env
        .spawn_fails(env.config().mount("proj", &ws, MountMode::ReadWrite))
        .await;
    assert!(err.to_string().contains("not empty"), "{err}");
    fs::remove_dir_all(&ws).unwrap();
    removed(&env, "sync root");

    // The seal after the import fails: core destroys through the handle.
    env.guest
        .fail_next_seal("remount read-only: Operation not permitted");
    let docs = env.guest_path("docs");
    let err = env
        .spawn_fails(env.config().mount("docs", &docs, MountMode::ReadOnly))
        .await;
    assert!(err.to_string().contains("Operation not permitted"), "{err}");
    removed(&env, "seal");

    // After all that, a spawn works, and the workspace leases were released clean.
    let sb = env
        .mgr
        .spawn(
            env.config()
                .mount("proj", env.guest_path("ws2"), MountMode::ReadWrite),
        )
        .await
        .unwrap();
    sb.destroy().await.unwrap();
    assert!(env.fake.sandboxes().is_empty());
}

#[tokio::test]
async fn a_spawn_that_creates_nothing_and_one_that_is_cancelled() {
    let env = Env::start().await;

    // A 429 on create: surfaced with the retry hint, and never sent again.
    env.fake.fail_next_on(
        Op::Create,
        Fault::RateLimited {
            retry_after_secs: Some(7),
            reset_in_secs: 30,
        },
    );
    let err = env.spawn_fails(env.config()).await;
    match &err {
        SandboxError::Protocol(p) => {
            assert_eq!(p.code(), codes::LIMIT_EXCEEDED);
            assert!(p.to_string().contains("retry after 7 s"), "{p}");
        }
        other => panic!("{other}"),
    }
    assert_eq!(env.fake.count(Op::Create), 1, "a 429 is not retried");
    assert_eq!(env.fake.count(Op::Stop) + env.fake.count(Op::Delete), 0);

    // The local limiter refuses after the provider's 429; wait it out for the next cases.
    let fresh = Env::start().await;

    // A create whose answer is lost: the backend looks for the sandbox by name.
    fresh.fake.fail_next_on(Op::Create, Fault::DropConnection);
    let err = fresh.spawn_fails(fresh.config()).await;
    assert!(matches!(err, SandboxError::Unavailable(_)), "{err}");
    assert_eq!(fresh.fake.count(Op::GetSandbox), 1);

    // A spawn dropped while `crabd prepare` runs: the sandbox is removed all the same.
    fresh
        .fake
        .fail_next_on(Op::Command, Fault::Delay(Duration::from_secs(2)));
    let cancelled =
        tokio::time::timeout(Duration::from_millis(300), fresh.mgr.spawn(fresh.config())).await;
    assert!(cancelled.is_err(), "the spawn was still running");
    assert_eq!(fresh.fake.sandboxes().len(), 1);
    wait_until("the cancelled spawn's sandbox is gone", || {
        fresh.fake.sandboxes().is_empty()
    })
    .await;
    assert_eq!(fresh.fake.count(Op::Stop), 1);
    assert_eq!(fresh.fake.count(Op::Delete), 1);
}

#[tokio::test]
async fn a_crabd_that_fails_its_pin_is_never_uploaded() {
    let env = Env::start_with(|s| s.config.crabd_sha256 = Some("0".repeat(64))).await;
    let err = env.spawn_fails(env.config()).await;
    assert!(matches!(err, SandboxError::DigestMismatch { .. }), "{err}");
    assert!(
        env.fake.requests().is_empty(),
        "nothing was sent to the provider"
    );

    // Image mode: the image carries crabd, nothing is uploaded but the token and the config.
    // As on the real provider with a template image (2026-12-03, R13): commands run as root
    // and the image has no `sudo`, so `crabd prepare` is sent without `sudo: true`.
    let env = Env::start_with(|s| {
        s.config.crabd = CrabdDelivery::Image;
        s.config.crabd_path = None;
        s.config.crabd_sha256 = None;
        s.guest = s.guest.clone().with_crabd_in_image().with_root_commands();
    })
    .await;
    env.fake.set_has_sudo(false);
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    let prepare = &env.fake.sandbox(&name).unwrap().commands[0];
    assert_eq!(prepare.command, "/opt/sandcrab/crabd");
    assert!(
        !prepare.sudo,
        "no sudo on an image whose commands run as root"
    );
    assert!(
        !env.guest
            .files(&name)
            .contains_key("/tmp/sandcrab-boot/crabd")
    );
    assert_eq!(bash(&sb, "echo ok").await.unwrap().stdout, "ok\n");
    sb.destroy().await.unwrap();
}

// ---------------------------------------------------------------------------------------
// Connection lifecycle
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_dropped_socket_reconnects() {
    let env = Env::start().await;
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    bash(&sb, "echo marker > survives.txt").await.unwrap();
    let before = env.guest.connections(&name);

    // Cut without a close frame, as the path does to an idle connection.
    env.guest.cut_connections(&name);
    let out = bash_eventually(&sb, "cat survives.txt").await;
    assert_eq!(out.stdout, "marker\n", "the same crabd, the same files");
    assert_eq!(sb.control_health(), ControlHealth::Connected);
    assert!(env.guest.connections(&name) > before);
    assert!(!sb.backend_exited() && !sb.is_destroyed());
    assert_eq!(
        env.fake.count(Op::GetSession),
        0,
        "the provider is asked only when a reconnect fails"
    );
    assert!(env.fake.sandbox(&name).unwrap().running);

    // Again, and the sandbox still works.
    env.guest.cut_connections(&name);
    assert_eq!(bash_eventually(&sb, "echo again").await.stdout, "again\n");
    sb.destroy().await.unwrap();
}

#[tokio::test]
async fn a_stopped_session_becomes_a_backend_exit() {
    let env = Env::start_with(|s| {
        s.reconnect = ReconnectPolicy::new(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_millis(300),
        );
    })
    .await;

    // Unreachable while the session runs: calls fail, the sandbox stays.
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    env.guest.set_unreachable(&name, true);
    env.guest.cut_connections(&name);
    let err = loop {
        match bash(&sb, "echo x").await {
            Err(e @ SandboxError::Unavailable(_)) => break e,
            Err(SandboxError::ConnectionLost(_)) => {}
            other => panic!("{other:?}"),
        }
    };
    assert!(!err.to_string().contains("127.0.0.1"), "{err}");
    assert!(
        env.fake.count(Op::GetSession) >= 1,
        "the status probe asked the provider"
    );
    assert!(!sb.backend_exited() && !sb.is_destroyed());
    env.guest.set_unreachable(&name, false);
    assert_eq!(bash_eventually(&sb, "echo back").await.stdout, "back\n");

    // The provider ends the session at its timeout: FIN without a close frame, then the
    // port URL answers 410, and the session reads `stopped`.
    assert!(env.fake.expire(&name).await);
    let err = loop {
        match bash(&sb, "echo x").await {
            Err(SandboxError::ConnectionLost(_)) => {}
            Err(e) => break e,
            Ok(out) => panic!("a call ran in a stopped session: {out:?}"),
        }
    };
    assert!(
        matches!(
            err,
            SandboxError::Unavailable(_) | SandboxError::NotFound { .. }
        ),
        "{err}"
    );
    wait_until("the sandbox is a backend exit", || sb.backend_exited()).await;
    assert!(env.mgr.take_backend_exits().contains(&sb.id()));
    // The stopped sandbox stayed listed at the provider; the teardown deletes it.
    wait_until("the stopped sandbox is deleted", || {
        env.fake.sandboxes().is_empty()
    })
    .await;
    assert!(sb.is_destroyed());
}

#[tokio::test]
async fn pings_keep_an_idle_connection_open() {
    // The guest cuts a connection that is silent for 400 ms and sends no ping of its own.
    let guest_ws = WsConfig {
        ping_interval: Duration::from_secs(60),
        idle_timeout: Duration::from_millis(400),
        ..WsConfig::default()
    };

    // With the host's pings the control connection survives the silence.
    let ws = guest_ws.clone();
    let env = Env::start_with(move |s| {
        s.guest = s.guest.clone().with_ws(ws);
        s.ws.ping_interval = Duration::from_millis(100);
    })
    .await;
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    let before = env.guest.connections(&name);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(sb.control_health(), ControlHealth::Connected);
    assert_eq!(bash(&sb, "echo held").await.unwrap().stdout, "held\n");
    assert_eq!(
        env.guest.connections(&name),
        before,
        "no reconnect was needed"
    );
    sb.destroy().await.unwrap();

    // Without them it is cut, and the next call has to reconnect.
    let env = Env::start_with(move |s| {
        s.guest = s.guest.clone().with_ws(guest_ws);
        s.ws.ping_interval = Duration::from_secs(60);
    })
    .await;
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    let before = env.guest.connections(&name);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(bash_eventually(&sb, "echo back").await.stdout, "back\n");
    assert!(
        env.guest.connections(&name) > before,
        "the idle connection was cut"
    );
    sb.destroy().await.unwrap();
}

// ---------------------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn what_the_backend_cannot_do_is_refused_by_name() {
    let env = Env::start_with(|s| s.config.max_session_secs = 3600).await;
    let ws = env.guest_path("ws");
    let resources = |vcpu, memory_mb, disk_mb| ResourceOverrides {
        vcpu,
        memory_mb,
        disk_mb,
        ..ResourceOverrides::default()
    };
    let cases: Vec<(&str, SandboxConfig, &str)> = vec![
        (
            "forwards",
            env.config().forward(8080),
            "forwards are not supported by the vercel backend",
        ),
        (
            "ports",
            env.config().port(8080),
            "published ports are not supported by the vercel backend",
        ),
        ("tmp_exec", env.config().tmp_exec(true), "/tmp options"),
        ("tmp_size_mb", env.config().tmp_size_mb(64), "/tmp options"),
        (
            "pids_max",
            env.config().resources(ResourceOverrides {
                pids_max: Some(64),
                ..ResourceOverrides::default()
            }),
            "process limits",
        ),
        (
            "nofile",
            env.config().resources(ResourceOverrides {
                nofile: Some(1024),
                ..ResourceOverrides::default()
            }),
            "process limits",
        ),
        ("no ttl", env.config().ttl(None), "without a TTL"),
        (
            "ttl over the session limit",
            env.config().ttl(Some(Duration::from_secs(3500))),
            "max_session_secs = 3600",
        ),
        (
            "odd memory",
            env.config().resources(resources(None, Some(512), None)),
            "memory_mb = 512 with vcpu = 1",
        ),
        (
            "memory not 2048 per vcpu",
            env.config().resources(resources(Some(2), Some(2048), None)),
            "ask for memory_mb = 4096",
        ),
        (
            "odd vcpus",
            env.config().resources(resources(Some(3), Some(6144), None)),
            "vcpu = 3",
        ),
        (
            "disk",
            env.config()
                .resources(resources(None, None, Some(100 * 1024))),
            "disk_mb = 102400",
        ),
        (
            "block volume",
            env.config().mount("vol", &ws, MountMode::ReadWrite),
            "block volume",
        ),
        (
            "live host mount",
            env.config().host_mount(&env.project, MountMode::ReadWrite),
            "cannot share a host directory live",
        ),
    ];
    for (what, config, words) in cases {
        let err = env
            .mgr
            .spawn(config)
            .await
            .err()
            .unwrap_or_else(|| panic!("{what} was accepted"));
        assert!(
            matches!(err, SandboxError::PolicyUnenforceable(_)),
            "{what}: {err:?}"
        );
        assert!(err.to_string().contains(words), "{what}: {err}");
    }

    // A template without an image in the config is a template error that names it.
    let err = env
        .mgr
        .spawn(SandboxConfig::from_template("noimage").ttl(Some(Duration::from_secs(60))))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&err, SandboxError::Template(m) if m.contains("noimage")),
        "{err}"
    );

    // An even vCPU count with its memory is fine: the refusals above are not a blanket no.
    assert!(
        env.fake.requests().is_empty(),
        "a refusal is made before anything is sent to the provider"
    );
    let sb = env
        .mgr
        .spawn(env.config().resources(resources(Some(2), Some(4096), None)))
        .await
        .unwrap();
    assert_eq!(env.fake.sandbox(&env.name(&sb)).unwrap().vcpus, 2);
    sb.destroy().await.unwrap();
}

// ---------------------------------------------------------------------------------------
// The create body
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn the_create_body_always_carries_a_network_policy_and_persistent_false() {
    let env = Env::start().await;
    assert!(
        env.backend
            .enforces_network_policy(&NetworkConfig::disabled())
    );
    let cases = [
        (
            None,
            json!({"mode": "deny-all"}),
            json!({"mode": "deny-all"}),
        ),
        (
            Some(NetworkConfig::disabled()),
            json!({"mode": "deny-all"}),
            json!({"mode": "deny-all"}),
        ),
        (
            Some(NetworkConfig::unrestricted()),
            json!({"allow": ["*"], "subnets": {"deny": ["169.254.0.0/16"]}}),
            json!({"mode": "custom", "allowedDomains": ["*"], "deniedCIDRs": ["169.254.0.0/16"]}),
        ),
        (
            Some(NetworkConfig::egress_restricted([
                "example.com",
                "*.example.org",
            ])),
            json!({"allow": ["example.com", "*.example.org"]}),
            json!({"mode": "custom", "allowedDomains": ["example.com", "*.example.org"]}),
        ),
    ];
    for (network, sent, stored) in cases {
        let mut config = env.config();
        config.network = network;
        let sb = env.mgr.spawn(config).await.unwrap();
        let name = env.name(&sb);
        let body = env.fake.create_bodies().pop().unwrap();
        assert_eq!(body["networkPolicy"], sent);
        assert_eq!(body["persistent"], json!(false));
        assert_eq!(body["name"], json!(name));
        assert_eq!(body["projectId"], json!(FakeProvider::PROJECT_ID));
        assert_eq!(body["image"], json!(IMAGE));
        assert_eq!(body["ports"], json!([7070]));
        assert_eq!(body["timeout"], json!(720_000));
        assert_eq!(body["resources"], json!({"vcpus": 1}));
        assert_eq!(body["region"], json!("iad1"));
        assert_eq!(
            body["tags"],
            json!({"sandcrab": "1", "sandcrab-instance": INSTANCE})
        );
        // What the provider stored is what was asked, from the first moment.
        assert_eq!(env.fake.sandbox(&name).unwrap().network_policy, stored);
        sb.destroy().await.unwrap();
    }
    for body in env.fake.create_bodies() {
        assert!(body.get("networkPolicy").is_some() && body["persistent"] == json!(false));
    }
    assert_eq!(
        env.fake.count(Op::NetworkPolicy),
        0,
        "never tightened after the fact"
    );
}

// ---------------------------------------------------------------------------------------
// TTL
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn the_provider_timeout_follows_the_ttl() {
    let env = Env::start().await;
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let (id, name) = (sb.id(), env.name(&sb));
    let timeout = |env: &Env| Duration::from_millis(env.fake.sandbox(&name).unwrap().timeout_ms);
    assert_eq!(timeout(&env), Duration::from_secs(720));
    assert_eq!(
        env.backend.session_timeout(id).await,
        Some(Duration::from_secs(720))
    );

    // A longer TTL extends the session: TTL from now, plus the margin.
    env.backend
        .set_ttl(id, Some(Duration::from_secs(3600)))
        .await
        .unwrap();
    sb.set_ttl(Some(Duration::from_secs(3600))).unwrap();
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);
    let granted = timeout(&env);
    assert!(
        granted >= Duration::from_secs(3720) && granted < Duration::from_secs(3780),
        "{granted:?}"
    );
    assert_eq!(env.backend.session_timeout(id).await, Some(granted));

    // A shorter one needs no call: the manager destroys at the TTL.
    env.backend
        .set_ttl(id, Some(Duration::from_secs(60)))
        .await
        .unwrap();
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);
    assert_eq!(timeout(&env), granted);

    // No TTL is refused here as at spawn.
    let err = env.backend.set_ttl(id, None).await.unwrap_err();
    assert!(
        matches!(&err, SandboxError::PolicyUnenforceable(m) if m.contains("without a TTL")),
        "{err}"
    );

    // Past the configured session limit: refused before the provider is asked.
    let err = env
        .backend
        .set_ttl(id, Some(Duration::from_secs(86_400)))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("max_session_secs = 86400"),
        "{err}"
    );
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);

    // Past the plan's limit: the provider's refusal is returned as is, and nothing changes.
    env.fake.set_plan_max_timeout(Duration::from_secs(2 * 3600));
    let err = env
        .backend
        .set_ttl(id, Some(Duration::from_secs(3 * 3600)))
        .await
        .unwrap_err();
    match &err {
        SandboxError::Backend { message, .. } => {
            assert!(message.contains("sandbox_timeout_invalid"), "{message}");
        }
        other => panic!("{other}"),
    }
    assert_eq!(timeout(&env), granted);
    assert_eq!(env.backend.session_timeout(id).await, Some(granted));

    // An unknown sandbox, and one that is gone.
    assert!(matches!(
        env.backend
            .set_ttl(SandboxId::new(), Some(Duration::from_secs(60)))
            .await,
        Err(SandboxError::NotFound { .. })
    ));
    sb.destroy().await.unwrap();
    assert!(matches!(
        env.backend.set_ttl(id, Some(Duration::from_secs(60))).await,
        Err(SandboxError::NotFound { .. })
    ));
}

// ---------------------------------------------------------------------------------------
// Reaping
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_restarted_backend_reaps_its_predecessors_sandboxes_and_no_one_elses() {
    let env = Env::start().await;
    let client = env.fake.client();
    let leftover = |name: String, instance: Option<&str>| {
        let mut tags = BTreeMap::from([(TAG_MANAGED.to_owned(), "1".to_owned())]);
        if let Some(instance) = instance {
            tags.insert(TAG_INSTANCE.to_owned(), instance.to_owned());
        }
        CreateSandbox {
            name,
            image: Some(IMAGE.to_owned()),
            ports: vec![7070],
            timeout: Duration::from_secs(720),
            vcpus: 1,
            region: None,
            network_policy: NetworkPolicy::DenyAll,
            tags,
        }
    };
    let mine = InstanceId::parse(INSTANCE).unwrap();
    let other = InstanceId::parse("ffeeddccbbaa9988").unwrap();

    // What the predecessor of this server left: one still running, one stopped (it stays
    // listed and keeps its name until deleted).
    let running = mine.sandbox_name(SandboxId::new());
    let stopped = mine.sandbox_name(SandboxId::new());
    client
        .create(&leftover(running.clone(), Some(INSTANCE)))
        .await
        .unwrap();
    let s = client
        .create(&leftover(stopped.clone(), Some(INSTANCE)))
        .await
        .unwrap();
    client.stop(&s.session.id).await.unwrap();
    // Not ours: another server's sandbox, something else in the project, and a sandbox
    // under our prefix that does not carry our tag.
    let theirs = other.sandbox_name(SandboxId::new());
    let unrelated = "some-other-app".to_owned();
    let untagged = mine.sandbox_name(SandboxId::new());
    client
        .create(&leftover(theirs.clone(), Some(other.as_str())))
        .await
        .unwrap();
    client
        .create(&leftover(unrelated.clone(), None))
        .await
        .unwrap();
    client
        .create(&leftover(untagged.clone(), None))
        .await
        .unwrap();
    // And one this process runs.
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let live = env.name(&sb);

    let report = env.backend.reap_orphans().await.unwrap();
    let mut removed: Vec<(String, bool)> = report
        .removed
        .iter()
        .map(|r| (r.name.clone(), r.was_running))
        .collect();
    removed.sort();
    let mut expected = vec![(running.clone(), true), (stopped.clone(), false)];
    expected.sort();
    assert_eq!(removed, expected);
    assert_eq!(report.tracked, 1);
    assert_eq!(report.foreign, std::slice::from_ref(&untagged));
    assert!(report.failed.is_empty(), "{:?}", report.failed);

    let mut left: Vec<String> = env.fake.sandboxes().into_iter().map(|s| s.name).collect();
    left.sort();
    let mut expected = vec![theirs, unrelated, untagged, live.clone()];
    expected.sort();
    assert_eq!(left, expected);
    assert!(env.fake.sandbox(&live).unwrap().running);
    assert_eq!(bash(&sb, "echo alive").await.unwrap().stdout, "alive\n");

    // Nothing more to do the second time.
    let again = env.backend.reap_orphans().await.unwrap();
    assert!(again.removed.is_empty() && again.tracked == 1);
    sb.destroy().await.unwrap();
}

// ---------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// The port URL and the `crabd` token appear in no log line at `TRACE`, in no `Debug` and
/// in no error, through a spawn, calls, a dropped connection, an unreachable port, a failed
/// spawn and a destroy.
#[tokio::test]
async fn the_port_url_and_the_crabd_token_never_reach_logs_debug_or_errors() {
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish();
    // Process-wide, not for this thread only: a callsite first reached by another test's
    // thread would otherwise be cached as disabled. Other tests' lines land here too; they
    // carry other tokens and ports and do no harm.
    tracing::subscriber::set_global_default(subscriber).expect("the only subscriber here");

    let env = Env::start_with(|s| {
        s.reconnect = ReconnectPolicy::new(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_millis(200),
        );
    })
    .await;
    let mut shown = String::new();
    let sb = env.mgr.spawn(env.config()).await.unwrap();
    let name = env.name(&sb);
    let token = env.guest.token(&name).unwrap().expose().to_owned();
    let info = env.fake.client().sandbox(&name).await.unwrap();
    let url = info.routes[0].url.expose().to_owned();
    let authority = url.trim_start_matches("http://").to_owned();
    assert!(authority.starts_with("127.0.0.1:"), "the guest's port");

    bash(&sb, "echo one").await.unwrap();
    shown.push_str(&format!("{sb:?} {:?} {:?}", sb.connector(), env.backend));
    shown.push_str(&format!("{:?}", sb.info()));

    env.guest.cut_connections(&name);
    bash_eventually(&sb, "echo two").await;
    env.guest.set_unreachable(&name, true);
    env.guest.cut_connections(&name);
    for _ in 0..3 {
        if let Err(e) = bash(&sb, "echo three").await {
            shown.push_str(&format!("{e} {e:?}"));
        }
    }
    env.guest.set_unreachable(&name, false);
    bash_eventually(&sb, "echo four").await;
    sb.destroy().await.unwrap();

    env.guest.set_new_sandboxes_unreachable(true);
    let err = env.spawn_fails(env.config()).await;
    shown.push_str(&format!("{err} {err:?}"));

    let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        logged.contains("vercel api call"),
        "the log capture works: {logged}"
    );
    for (what, text) in [("logs", &logged), ("Debug and errors", &shown)] {
        assert!(!text.contains(&token), "the crabd token is in the {what}");
        assert!(!text.contains(&authority), "the port URL is in the {what}");
    }
}
