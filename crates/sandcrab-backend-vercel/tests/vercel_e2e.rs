//! Live end to end against real Vercel sandboxes. On demand only: every test is ignored and
//! also does nothing unless `SANDCRAB_VERCEL_E2E=1`. Never part of a push build; see
//! `docs/ci.md` and `.github/workflows/e2e-vercel.yml`.
//!
//! ```text
//! SANDCRAB_VERCEL_E2E=1 cargo test -p sandcrab-backend-vercel --test vercel_e2e -- \
//!     --ignored --test-threads=1 --nocapture
//! ```
//!
//! | Variable | What |
//! | --- | --- |
//! | `SANDCRAB_VERCEL_E2E` | `1` to run |
//! | `SANDCRAB_VERCEL_TOKEN` | The provider token (never printed) |
//! | `SANDCRAB_VERCEL_TEAM_ID`, `SANDCRAB_VERCEL_PROJECT_ID` | The account's ids |
//! | `SANDCRAB_VERCEL_CRABD_DELIVERY` | Optional: `upload` (the default) or `image` |
//! | `SANDCRAB_VERCEL_CRABD` | Upload mode: a static `linux/amd64` `crabd` built from this tree (`scripts/build-crabd.sh x86_64`) |
//! | `SANDCRAB_VERCEL_CRABD_SHA256` | Its pin. Optional: without it the file's own digest is the pin |
//! | `SANDCRAB_VERCEL_IMAGE` | Upload mode: optional, another image than [`MANAGED_IMAGE`]. Image mode: required, the reference `templates/push-vercel.sh base` printed. By digest either way |
//! | `SANDCRAB_VERCEL_API_BASE` | Optional: another API endpoint (`https://…`, or `http://` on loopback) |
//! | `SANDCRAB_VERCEL_MAX_SESSION_SECS` | Optional: the plan's session limit (default 2700, the Hobby plan) |
//!
//! Upload mode sends `crabd` into the provider's managed image at every spawn (commands as uid
//! 1000, with `sudo`). Image mode boots the pushed `base` template image, which carries
//! `crabd` at `/opt/sandcrab/crabd` (commands as root, no `sudo`).
//!
//! Three sandboxes in all, one per test, each with a session of at most 7 minutes that the
//! test ends after about one:
//!
//! | Test | Sandbox | Checks |
//! | --- | --- | --- |
//! | `doctor_token_and_project` | none | The call `sandcrab doctor` makes; the `crabd` pin |
//! | `core_tools_process_ttl` | no mounts, network `disabled` | Spawn time, the image digest, tools, a process, `disabled`, link-local, warm call latency, TTL extension |
//! | `mounts_sync_and_seal` | three synced mounts, network `unrestricted` | Sync in, the sealed read-only mount, a hostile tree from the guest, sync out on demand and at destroy, a conflict, `unrestricted`, link-local |
//! | `egress_reconnect_reap` | no mounts, network `egress_restricted` | The allowlist, link-local, reconnect after `crabd` went silent for 12 s, reap by name prefix, the backend exit that follows |
//! | `zz_cleanup_by_prefix` | none | Stops and deletes whatever is named `sc-e2e0…`; the workflow runs it even after a failure |
//!
//! Every test removes what it created under its own name prefix whether it passed or not.
//! Lines starting with `E2E-METRIC` carry the measured numbers.
//!
//! Always with `--test-threads=1`: `zz_cleanup_by_prefix` removes every `sc-e2e0…` sandbox,
//! one of a test still running included, and the timings are only honest while nothing else
//! is uploading. Two runs at once against one project disturb each other for the same
//! reason; the workflow serializes them.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sandcrab_backend_vercel::api::{Status, VercelClient};
use sandcrab_backend_vercel::{
    ClientConfig, CrabdDelivery, ImageRef, InstanceId, TIMEOUT_MARGIN, VercelBackend, VercelConfig,
    WsTiming,
};
use sandcrab_core::sync::{OnConflict, SyncOutOptions, SyncStatus};
use sandcrab_core::{
    ControlHealth, ManagerConfig, MountMode, MountPolicy, MountRoot, NetworkConfig, PinStore,
    ProcessEvent, ReconnectPolicy, ResourceOverrides, Sandbox, SandboxConfig, SandboxError,
    SandboxManager, TemplateRegistry, WorkspaceRegistry,
};
use sandcrab_protocol::{BashParams, BashResult, ProcessOpenParams, ToolCall, ToolResult};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The provider's managed image (Ubuntu, commands as uid 1000 with `sudo`), by the digest
/// the provider reported on 2026-12-03. Create accepts the reference by digest and reports
/// the same digest back.
const MANAGED_IMAGE: &str = "vercel/sandbox/universal@sha256:ab5c366dfa74a8f0b32686114c4abaf24b5870ff6a1edb4ccb174eae85a556cd";

/// Instance ids of this suite start with it, so every sandbox it creates is named
/// `sc-e2e0…` and can be found again by that prefix.
const E2E_MARK: &str = "e2e0";
/// What [`zz_cleanup_by_prefix`] removes.
const E2E_NAME_PREFIX: &str = "sc-e2e0";

/// The TTL of every sandbox here: a provider session of 7 minutes.
const TTL: Duration = Duration::from_secs(300);
/// One test may take this long, cleanup not included.
const TEST_DEADLINE: Duration = Duration::from_secs(420);

const WARM_CALLS: usize = 50;

struct LiveEnv {
    token: String,
    team_id: String,
    project_id: String,
    /// Upload mode only: the local `crabd` and its pin.
    crabd: Option<(PathBuf, String)>,
    image: String,
    api_base: Option<String>,
    max_session_secs: u64,
}

impl LiveEnv {
    /// `None` unless `SANDCRAB_VERCEL_E2E=1`. A variable that is missing then is a failure,
    /// not a skip.
    fn from_env() -> Option<Self> {
        if std::env::var("SANDCRAB_VERCEL_E2E").as_deref() != Ok("1") {
            eprintln!("skipped: set SANDCRAB_VERCEL_E2E=1 to run against real sandboxes");
            return None;
        }
        let need = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| panic!("{name} is not set"))
        };
        let opt = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let (crabd, image) = match opt("SANDCRAB_VERCEL_CRABD_DELIVERY").as_deref() {
            None | Some("upload") => {
                let crabd = PathBuf::from(need("SANDCRAB_VERCEL_CRABD"));
                let bytes = fs::read(&crabd).unwrap_or_else(|e| panic!("{}: {e}", crabd.display()));
                assert_eq!(
                    &bytes[..4],
                    b"\x7fELF",
                    "SANDCRAB_VERCEL_CRABD is not an ELF binary"
                );
                // e_machine 62: x86-64, the only architecture the provider boots.
                assert_eq!(
                    u16::from_le_bytes([bytes[18], bytes[19]]),
                    62,
                    "SANDCRAB_VERCEL_CRABD is not an x86_64 binary"
                );
                let pin = opt("SANDCRAB_VERCEL_CRABD_SHA256").unwrap_or_else(|| sha256_hex(&bytes));
                let image =
                    opt("SANDCRAB_VERCEL_IMAGE").unwrap_or_else(|| MANAGED_IMAGE.to_owned());
                (Some((crabd, pin)), image)
            }
            Some("image") => (None, need("SANDCRAB_VERCEL_IMAGE")),
            Some(other) => panic!("SANDCRAB_VERCEL_CRABD_DELIVERY = {other}: upload or image"),
        };
        Some(Self {
            token: need("SANDCRAB_VERCEL_TOKEN"),
            team_id: need("SANDCRAB_VERCEL_TEAM_ID"),
            project_id: need("SANDCRAB_VERCEL_PROJECT_ID"),
            crabd,
            image,
            api_base: opt("SANDCRAB_VERCEL_API_BASE"),
            max_session_secs: opt("SANDCRAB_VERCEL_MAX_SESSION_SECS")
                .map_or(2700, |v| v.parse().expect("a number of seconds")),
        })
    }

    fn config(&self) -> VercelConfig {
        let mut config = VercelConfig::new(&self.team_id, &self.project_id);
        match &self.crabd {
            Some((path, pin)) => {
                config.crabd = CrabdDelivery::Upload;
                config.crabd_path = Some(path.clone());
                config.crabd_sha256 = Some(pin.clone());
            }
            None => config.crabd = CrabdDelivery::Image,
        }
        config.max_session_secs = self.max_session_secs;
        config.api_base.clone_from(&self.api_base);
        config.images.insert(
            "base".into(),
            ImageRef::parse(&self.image)
                .expect("the image is pinned by digest")
                .into(),
        );
        config
    }

    fn client_config(&self) -> ClientConfig {
        self.config()
            .client_config_with(Some(&self.token))
            .expect("the config is valid")
    }
}

/// What a test may change before the backend is built.
struct Setup {
    ws: WsTiming,
    reconnect: ReconnectPolicy,
}

struct Live {
    _tmp: tempfile::TempDir,
    /// The test's directory on this host. Workspaces and the ad-hoc mount live in it.
    base: PathBuf,
    env: LiveEnv,
    instance: InstanceId,
    backend: VercelBackend,
    mgr: SandboxManager,
}

impl Live {
    fn new(env: LiveEnv, tweak: impl FnOnce(&mut Setup)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let mut setup = Setup {
            ws: WsTiming::default(),
            reconnect: ReconnectPolicy::default(),
        };
        tweak(&mut setup);

        let fresh = InstanceId::generate().unwrap();
        let instance =
            InstanceId::parse(&format!("{E2E_MARK}{}", &fresh.as_str()[E2E_MARK.len()..])).unwrap();
        let backend =
            VercelBackend::with_parts(env.config(), env.client_config(), instance.clone())
                .unwrap()
                .with_ws_timing(setup.ws)
                .with_reconnect_policy(setup.reconnect)
                .with_ready_timeout(Duration::from_secs(60));

        // The repository's own templates: `base` maps onto the managed image.
        let templates =
            TemplateRegistry::load(
                &[Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates")],
            )
            .unwrap();
        let workspaces = WorkspaceRegistry::open(base.join("state")).unwrap();
        for (name, dir) in [("proj", "proj"), ("docs", "docs")] {
            fs::create_dir_all(base.join(dir)).unwrap();
            workspaces.register_host_dir(name, base.join(dir)).unwrap();
        }
        let manager = ManagerConfig {
            ready_timeout: Duration::from_secs(60),
            // Hermetic: never read this host's pin store.
            template_pins: Some(PinStore::open(base.join("no-pins"))),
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
            env,
            instance,
            backend,
            mgr,
        }
    }

    fn client(&self) -> &VercelClient {
        self.backend.client()
    }

    /// One vCPU, the 2048 MiB that go with it, a 5 minute TTL.
    fn config(&self) -> SandboxConfig {
        SandboxConfig::from_template("base")
            .ttl(Some(TTL))
            .resources(ResourceOverrides {
                vcpu: Some(1),
                memory_mb: Some(2048),
                ..ResourceOverrides::default()
            })
    }

    async fn listed(&self) -> Vec<String> {
        self.client()
            .list_by_name_prefix(&self.instance.name_prefix())
            .await
            .expect("list by name prefix")
            .into_iter()
            .map(|s| s.name)
            .collect()
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn metric(name: &str, value: impl std::fmt::Display) {
    println!("E2E-METRIC {name}={value}");
}

fn ms(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

/// Stop and delete every sandbox whose name starts with `prefix`. Returns the names found.
async fn sweep(client: &VercelClient, prefix: &str) -> Vec<String> {
    let listed = match client.list_by_name_prefix(prefix).await {
        Ok(listed) => listed,
        Err(e) => {
            eprintln!("cleanup: listing `{prefix}` failed: {e}");
            return vec![format!("<listing failed: {e}>")];
        }
    };
    let mut names = Vec::new();
    for sandbox in listed {
        if let Some(session) = &sandbox.current_session_id
            && sandbox.status != Status::Stopped
            && let Err(e) = client.stop(session).await
        {
            eprintln!("cleanup: stop of {}: {e}", sandbox.name);
        }
        match client.delete(&sandbox.name).await {
            Ok(_) => {}
            Err(e) if e.is_not_found() => {}
            Err(e) => eprintln!("cleanup: delete of {}: {e}", sandbox.name),
        }
        names.push(sandbox.name);
    }
    names
}

/// Run `body` against a fresh [`Live`], then remove whatever is left under its name prefix:
/// after a pass (where anything left is itself a failure), a panic, or the deadline.
async fn live_test<F, Fut>(tweak: impl FnOnce(&mut Setup), body: F)
where
    F: FnOnce(Arc<Live>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(env) = LiveEnv::from_env() else {
        return;
    };
    let live = Arc::new(Live::new(env, tweak));
    let task = tokio::spawn(body(Arc::clone(&live)));
    let abort = task.abort_handle();
    let outcome = tokio::time::timeout(TEST_DEADLINE, task).await;
    abort.abort();
    let left = sweep(live.client(), &live.instance.name_prefix()).await;
    match outcome {
        Err(_) => panic!("the test did not finish within {TEST_DEADLINE:?}; removed {left:?}"),
        Ok(Err(e)) if e.is_panic() => {
            eprintln!("cleanup after a failure removed {left:?}");
            std::panic::resume_unwind(e.into_panic());
        }
        Ok(Err(e)) => panic!("the test task ended: {e}"),
        Ok(Ok(())) => assert!(
            left.is_empty(),
            "the test passed but left sandboxes at the provider: {left:?}"
        ),
    }
}

async fn bash_with(sb: &Sandbox, command: &str, timeout_ms: Option<u64>) -> BashResult {
    let call = ToolCall::Bash(BashParams {
        command: command.into(),
        cwd: None,
        env: BTreeMap::default(),
        timeout_ms,
    });
    match sb.call_tool(call).await {
        Ok(ToolResult::Bash(result)) => result,
        Ok(other) => panic!("not a bash result: {other:?}"),
        Err(e) => panic!("bash `{command}` failed: {e}"),
    }
}

async fn bash(sb: &Sandbox, command: &str) -> BashResult {
    bash_with(sb, command, None).await
}

/// A command that must exit 0; its stdout, trimmed.
async fn sh(sb: &Sandbox, command: &str) -> String {
    let out = bash(sb, command).await;
    assert_eq!(out.exit_code, Some(0), "`{command}`: {out:?}");
    out.stdout.trim().to_owned()
}

/// A command that must not exit 0; its stdout and stderr.
async fn sh_fails(sb: &Sandbox, command: &str) -> String {
    let out = bash(sb, command).await;
    assert_ne!(out.exit_code, Some(0), "`{command}` worked: {out:?}");
    format!("{}{}", out.stdout, out.stderr)
}

/// A native tool by its wire name; the result as JSON.
async fn tool(sb: &Sandbox, name: &str, params: Value) -> Value {
    let call = ToolCall::from_method_params(name, params).expect("valid params");
    sb.call_tool(call)
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .to_value()
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let at = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[at]
}

async fn warm_calls(sb: &Sandbox, name: &str, call: impl Fn() -> ToolCall) {
    for _ in 0..5 {
        sb.call_tool(call()).await.expect("warm-up call");
    }
    let mut times = Vec::with_capacity(WARM_CALLS);
    for _ in 0..WARM_CALLS {
        let t0 = Instant::now();
        sb.call_tool(call()).await.expect("warm call");
        times.push(t0.elapsed());
    }
    times.sort();
    metric(&format!("warm_{name}_min_ms"), ms(times[0]));
    metric(&format!("warm_{name}_p50_ms"), ms(percentile(&times, 0.5)));
    metric(&format!("warm_{name}_p95_ms"), ms(percentile(&times, 0.95)));
    metric(&format!("warm_{name}_max_ms"), ms(times[times.len() - 1]));
}

/// Spawn, with the wall time and the backend's own marks printed under `label`.
async fn spawn_timed(live: &Live, label: &str, config: SandboxConfig) -> Sandbox {
    let t0 = Instant::now();
    let sb = live
        .mgr
        .spawn(config)
        .await
        .unwrap_or_else(|e| panic!("spawn ({label}) failed: {e}"));
    metric(&format!("spawn_{label}_ms"), ms(t0.elapsed()));
    let marks = sb.timings().snapshot();
    let mut last = marks.spawn_requested;
    for (name, at) in &marks.custom {
        metric(&format!("spawn_{label}_step_{name}_ms"), ms(*at - last));
        last = *at;
    }
    if let Some(ready) = marks.ready {
        metric(&format!("spawn_{label}_step_ready_ms"), ms(ready - last));
    }
    sb
}

/// Link-local, where cloud metadata services live, must not answer in any network mode.
async fn link_local_unreachable(sb: &Sandbox) {
    let out = bash(
        sb,
        "curl -sS -m 4 -o /dev/null -w '%{http_code}' http://169.254.169.254/latest/meta-data/",
    )
    .await;
    assert_ne!(out.exit_code, Some(0), "link-local answered: {out:?}");
}

const CURL_CODE: &str = "curl -sS -m 10 -o /dev/null -w '%{http_code}'";

// ---------------------------------------------------------------------------------------
// doctor: token and project
// ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: needs SANDCRAB_VERCEL_E2E=1 and provider credentials"]
async fn doctor_token_and_project() {
    let Some(env) = LiveEnv::from_env() else {
        return;
    };
    // Upload mode: the pin `doctor` checks, the file is the pinned one.
    if let Some((path, pin)) = &env.crabd {
        assert_eq!(
            &sha256_hex(&fs::read(path).unwrap()),
            pin,
            "SANDCRAB_VERCEL_CRABD does not match its pin"
        );
    }
    // The one call `sandcrab doctor --backend vercel` makes: it needs the token, the team
    // and the project to be right.
    let client = VercelClient::new(env.client_config()).unwrap();
    let query = sandcrab_backend_vercel::api::ListQuery {
        name_prefix: Some("sc-".into()),
        tag: None,
        limit: Some(1),
    };
    let page = client
        .list_page(&query, None)
        .await
        .expect("the provider lists the project's sandboxes");
    assert!(page.sandboxes.len() <= 1);
}

// ---------------------------------------------------------------------------------------
// One sandbox without mounts: spawn, tools, a process, `disabled`, latency, TTL
// ---------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: needs SANDCRAB_VERCEL_E2E=1 and provider credentials"]
async fn core_tools_process_ttl() {
    live_test(|_| {}, |live| async move {
        let sb = spawn_timed(&live, "no_mounts", live.config()).await;
        let name = live.backend.sandbox_name(sb.id());
        assert!(name.starts_with(E2E_NAME_PREFIX), "{name}");

        // crabd: this tree's version, with sync, as the second user, in the template's workdir.
        let hello = sb.hello();
        assert_eq!(hello.crabd_version, env!("CARGO_PKG_VERSION"));
        assert!(hello.features.iter().any(|f| f == "workspace.sync"));
        assert_eq!(sh(&sb, "id -u; id -g; pwd").await, "1001\n1001\n/workspace");
        if live.env.crabd.is_none() {
            // Image mode: crabd is the image's, root's, and the sandbox user cannot change it.
            assert_eq!(
                sh(&sb, "stat -c '%u %a' /opt/sandcrab/crabd").await,
                "0 755"
            );
            sh_fails(&sb, "echo x >> /opt/sandcrab/crabd").await;
            sh_fails(&sb, "command -v sudo").await;
        }

        // At the provider: the pinned image, by digest, and the policy of the create call.
        let at_provider = live.client().sandbox(&name).await.unwrap();
        assert_eq!(at_provider.sandbox.status, Status::Running);
        let image = ImageRef::parse(&live.env.image).unwrap();
        let reported = at_provider.sandbox.image.clone().unwrap_or_default();
        assert!(image.matches_reported(&reported), "{reported}");
        assert_eq!(at_provider.sandbox.vcpus, 1);
        assert_eq!(at_provider.sandbox.memory, 2048);
        assert_eq!(
            Duration::from_millis(at_provider.session.timeout),
            TTL + TIMEOUT_MARGIN
        );
        let policy = at_provider.session.network_policy.clone().unwrap_or_default();
        assert_eq!(policy.mode, "deny-all");
        assert_eq!(at_provider.sandbox.tags["sandcrab-instance"], live.instance.as_str());

        // Native tools.
        let written = tool(
            &sb,
            "file_write",
            json!({"path": "/workspace/notes/hello.txt", "content": "alpha\nbeta\ngamma\n"}),
        )
        .await;
        assert_eq!(written["bytes_written"], 17, "{written}");
        let edited = tool(
            &sb,
            "file_edit",
            json!({"path": "/workspace/notes/hello.txt", "old_string": "beta", "new_string": "BETA"}),
        )
        .await;
        assert_eq!(edited["replacements"], 1, "{edited}");
        let read = tool(&sb, "file_read", json!({"path": "/workspace/notes/hello.txt"})).await;
        assert!(read["content"].as_str().unwrap().contains("BETA"), "{read}");
        let grep = tool(&sb, "grep", json!({"pattern": "gam+a", "root": "/workspace"})).await;
        assert_eq!(grep["matches"].as_array().unwrap().len(), 1, "{grep}");
        let glob = tool(&sb, "glob", json!({"pattern": "**/*.txt", "root": "/workspace"})).await;
        assert_eq!(glob["paths"].as_array().unwrap().len(), 1, "{glob}");
        let listed = tool(&sb, "list_dir", json!({"path": "/workspace"})).await;
        assert!(listed.to_string().contains("notes"), "{listed}");
        tool(
            &sb,
            "file_delete",
            json!({"path": "/workspace/notes", "recursive": true}),
        )
        .await;
        sh(&sb, "test ! -e /workspace/notes").await;

        // bash: a timeout kills the whole process group.
        let slow = bash_with(&sb, "sleep 30 & sleep 30", Some(1000)).await;
        assert!(slow.timed_out, "{slow:?}");
        assert_eq!(sh(&sb, "pgrep -c -x sleep || true").await, "0");

        // A process on its own connection.
        let params = ProcessOpenParams::new(
            "6f1c2a0e-3b4d-4c5e-8f90-123456789abc",
            vec![
                "sh".into(),
                "-c".into(),
                "echo from the process; sleep 1; echo $((6 * 7)); exit 3".into(),
            ],
        );
        let mut process = sb.open_process(params).await.expect("process.open");
        let mut stdout = Vec::new();
        let exit = loop {
            match process.output().next().await.expect("the process stream") {
                Some(ProcessEvent::Stdout(bytes)) => stdout.extend(bytes),
                Some(ProcessEvent::Stderr(_)) => {}
                Some(ProcessEvent::Exit(exit)) => break exit,
                None => panic!("the stream ended without an EXIT record"),
            }
        };
        assert_eq!(String::from_utf8_lossy(&stdout), "from the process\n42\n");
        assert_eq!(exit.code, Some(3));

        // `disabled`: no DNS, no connection, and no link-local.
        sh_fails(&sb, "getent hosts example.com").await;
        sh_fails(&sb, &format!("{CURL_CODE} https://example.com")).await;
        sh_fails(&sb, "curl -sS -m 4 -o /dev/null http://1.1.1.1/").await;
        link_local_unreachable(&sb).await;

        // Warm tool calls over the port URL.
        warm_calls(&sb, "bash_true", || {
            ToolCall::Bash(BashParams {
                command: "true".into(),
                cwd: None,
                env: BTreeMap::default(),
                timeout_ms: None,
            })
        })
        .await;
        sh(&sb, "echo warm > /workspace/warm.txt").await;
        warm_calls(&sb, "file_read", || {
            ToolCall::from_method_params("file_read", json!({"path": "/workspace/warm.txt"}))
                .unwrap()
        })
        .await;

        // TTL: the provider session is extended before the manager's deadline moves.
        let before = live.backend.session_timeout(sb.id()).await.unwrap();
        assert_eq!(before, TTL + TIMEOUT_MARGIN);
        let longer = Duration::from_secs(600);
        live.backend
            .set_ttl(sb.id(), Some(longer))
            .await
            .expect("extend-timeout");
        sb.set_ttl(Some(longer)).unwrap();
        let after = live.backend.session_timeout(sb.id()).await.unwrap();
        assert!(after >= longer + TIMEOUT_MARGIN, "{after:?}");
        let at_provider = live.client().sandbox(&name).await.unwrap();
        assert_eq!(Duration::from_millis(at_provider.session.timeout), after);
        metric("ttl_session_timeout_after_extend_s", after.as_secs());
        // Past the plan's session limit: refused here, nothing is sent.
        let err = live
            .backend
            .set_ttl(sb.id(), Some(Duration::from_secs(live.env.max_session_secs)))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SandboxError::PolicyUnenforceable(_)),
            "{err}"
        );
        // A shorter TTL needs no call.
        live.backend.set_ttl(sb.id(), Some(TTL)).await.unwrap();
        assert_eq!(sh(&sb, "echo still here").await, "still here");

        // Destroy: stop, then delete. Nothing stays listed.
        let t0 = Instant::now();
        sb.destroy().await.expect("destroy");
        metric("destroy_ms", ms(t0.elapsed()));
        let gone = live.client().sandbox(&name).await.unwrap_err();
        assert!(gone.is_not_found(), "{gone}");
        assert!(live.listed().await.is_empty());
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// Synced mounts: in, sealed read-only, a hostile tree, out, a conflict; `unrestricted`
// ---------------------------------------------------------------------------------------

fn is_symlink_to(path: &Path, target: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
        && fs::read_link(path).is_ok_and(|t| t == Path::new(target))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: needs SANDCRAB_VERCEL_E2E=1 and provider credentials"]
async fn mounts_sync_and_seal() {
    live_test(
        |_| {},
        |live| async move {
            let (proj, docs) = (live.base.join("proj"), live.base.join("docs"));
            let (adhoc, outside) = (live.base.join("adhoc"), live.base.join("outside"));
            fs::write(proj.join("a.txt"), "from the host\n").unwrap();
            fs::create_dir(proj.join("sub")).unwrap();
            fs::write(proj.join("sub/b.txt"), "nested\n").unwrap();
            fs::write(proj.join("run.sh"), "#!/bin/sh\necho ran\n").unwrap();
            fs::set_permissions(proj.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("a.txt", proj.join("link")).unwrap();
            fs::create_dir(proj.join("empty")).unwrap();
            fs::write(docs.join("readme.md"), "read me\n").unwrap();
            fs::create_dir_all(adhoc.join("ignored")).unwrap();
            fs::write(adhoc.join("note.txt"), "ad hoc\n").unwrap();
            fs::write(adhoc.join("ignored/big.bin"), "stays on the host\n").unwrap();
            // Beside the mounts: nothing from the guest may reach it.
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret.txt"), "host only\n").unwrap();
            let adhoc_guest = adhoc.display().to_string();

            let config = live
                .config()
                .mount("proj", "/workspace", MountMode::ReadWrite)
                .mount("docs", "/data/docs", MountMode::ReadOnly)
                .synced_host_mount(&adhoc, MountMode::ReadWrite, ["ignored/"])
                .network(NetworkConfig::unrestricted());
            let sb = spawn_timed(&live, "three_mounts", config).await;
            let name = live.backend.sandbox_name(sb.id());

            // In: content, modes, symlinks, empty directories, owned by the sandbox user.
            assert_eq!(sh(&sb, "id -u; pwd").await, "1001\n/workspace");
            assert_eq!(
                sh(
                    &sb,
                    "cat a.txt sub/b.txt; ./run.sh; readlink link; test -d empty && echo dir"
                )
                .await,
                "from the host\nnested\nran\na.txt\ndir"
            );
            assert_eq!(
                sh(&sb, "stat -c %u:%g . a.txt sub").await,
                "1001:1001\n1001:1001\n1001:1001"
            );
            assert_eq!(sh(&sb, "cat /data/docs/readme.md").await, "read me");
            assert_eq!(
                sh(
                    &sb,
                    &format!("cat {adhoc_guest}/note.txt; ls {adhoc_guest}")
                )
                .await,
                "ad hoc\nnote.txt",
                "the ignored directory stayed on the host"
            );

            // The read-only mount is sealed: a write is EROFS for the sandbox user, who has no
            // way to root and so no way to undo it.
            for write in [
                "touch /data/docs/new",
                "echo x >> /data/docs/readme.md",
                "rm /data/docs/readme.md",
                "mkdir /data/docs/d",
            ] {
                let said = sh_fails(&sb, write).await;
                assert!(said.contains("Read-only file system"), "`{write}`: {said}");
            }
            let options = sh(&sb, "findmnt -no OPTIONS /data/docs").await;
            assert!(options.split(',').any(|o| o == "ro"), "{options}");
            sh_fails(&sb, "sudo -n true").await;
            sh_fails(&sb, "mount -o remount,rw,bind /data/docs").await;
            sh_fails(&sb, "umount /data/docs").await;
            sh_fails(&sb, "umount -l /data/docs").await;
            assert_eq!(sh(&sb, "cat /data/docs/readme.md").await, "read me");
            // The bootstrap files are not the sandbox user's to change, and the prepare config
            // is not its to read.
            sh_fails(&sb, "touch /tmp/sandcrab-boot/x").await;
            sh_fails(&sb, "cat /tmp/sandcrab-boot/prepare.json").await;
            sh_fails(&sb, "echo x >> /tmp/sandcrab-boot/crabd").await;

            // `unrestricted`: HTTPS and plain HTTP work; link-local still does not.
            assert_eq!(
                sh(&sb, &format!("{CURL_CODE} https://example.com")).await,
                "200"
            );
            assert_eq!(
                sh(&sb, &format!("{CURL_CODE} http://example.com")).await,
                "200"
            );
            link_local_unreachable(&sb).await;
            let policy = live
                .client()
                .sandbox(&name)
                .await
                .unwrap()
                .session
                .network_policy
                .unwrap_or_default();
            assert_eq!(policy.mode, "custom");
            assert_eq!(policy.allowed_domains, ["*"]);
            assert_eq!(policy.denied_cidrs, ["169.254.0.0/16"]);

            // A hostile tree in the guest: symlinks that point out of the mount (absolute, and
            // relative to the host directory beside it), a directory swapped for a symlink, a
            // FIFO, a setuid file, a hard link.
            sh(
                &sb,
                "echo written in the sandbox > c.txt && rm a.txt \
             && ln -s /etc/passwd leak && ln -s ../outside esc \
             && rm -r sub && ln -s ../outside sub \
             && mkfifo pipe && cp /bin/true suid && chmod 4755 suid && ln c.txt hard.txt \
             && mkdir -p deep/dir && echo deep > deep/dir/f.txt",
            )
            .await;
            sh(
                &sb,
                &format!("echo from the guest > {adhoc_guest}/from-guest.txt"),
            )
            .await;

            // Out, on demand. The sandbox keeps running.
            let t0 = Instant::now();
            let report = sb
                .sync_out(SyncOutOptions::default())
                .await
                .expect("sync out");
            metric("sync_out_two_mounts_ms", ms(t0.elapsed()));
            assert!(report.all_synced(), "{report:?}");
            assert_eq!(report.mounts.len(), 2, "read-only mounts never sync out");
            assert_eq!(
                fs::read_to_string(proj.join("c.txt")).unwrap(),
                "written in the sandbox\n"
            );
            assert!(!proj.join("a.txt").exists());
            assert_eq!(
                fs::read_to_string(proj.join("deep/dir/f.txt")).unwrap(),
                "deep\n"
            );
            assert_eq!(
                fs::read_to_string(proj.join("hard.txt")).unwrap(),
                "written in the sandbox\n"
            );
            // Symlinks came back as symlinks: nothing was read or written through them.
            assert!(is_symlink_to(&proj.join("leak"), "/etc/passwd"));
            assert!(is_symlink_to(&proj.join("esc"), "../outside"));
            assert!(is_symlink_to(&proj.join("sub"), "../outside"));
            assert_eq!(
                fs::read_to_string(outside.join("secret.txt")).unwrap(),
                "host only\n"
            );
            assert_eq!(
                fs::read_dir(&outside).unwrap().count(),
                1,
                "nothing was written outside"
            );
            // Special files do not travel, and neither does a setuid bit.
            assert!(fs::symlink_metadata(proj.join("pipe")).is_err());
            let suid = fs::metadata(proj.join("suid")).unwrap();
            assert_eq!(
                suid.permissions().mode() & 0o7000,
                0,
                "{:o}",
                suid.permissions().mode()
            );
            // The ad-hoc mount: the guest's file is here, the ignored directory was left alone.
            assert_eq!(
                fs::read_to_string(adhoc.join("from-guest.txt")).unwrap(),
                "from the guest\n"
            );
            assert_eq!(
                fs::read_to_string(adhoc.join("ignored/big.bin")).unwrap(),
                "stays on the host\n"
            );
            assert_eq!(
                fs::read_to_string(docs.join("readme.md")).unwrap(),
                "read me\n"
            );

            // The host tree of the ad-hoc mount changes: the next copy back is refused, until
            // the caller says overwrite.
            fs::write(adhoc.join("host-edit.txt"), "edited on the host\n").unwrap();
            sh(&sb, &format!("echo second > {adhoc_guest}/second.txt")).await;
            let only_adhoc = |on_conflict| SyncOutOptions {
                mounts: Some(vec![adhoc.clone()]),
                on_conflict,
            };
            let refused = sb.sync_out(only_adhoc(OnConflict::Refuse)).await.unwrap();
            assert_eq!(
                refused.mounts[0].status,
                SyncStatus::Conflict,
                "{refused:?}"
            );
            assert!(!adhoc.join("second.txt").exists());
            let forced = sb
                .sync_out(only_adhoc(OnConflict::Overwrite))
                .await
                .unwrap();
            assert!(forced.all_synced(), "{forced:?}");
            assert_eq!(
                fs::read_to_string(adhoc.join("second.txt")).unwrap(),
                "second\n"
            );

            // Out, at destroy.
            sh(&sb, "echo last words > d.txt").await;
            sb.destroy().await.expect("destroy");
            assert_eq!(
                fs::read_to_string(proj.join("d.txt")).unwrap(),
                "last words\n"
            );
            assert_eq!(
                fs::read_to_string(outside.join("secret.txt")).unwrap(),
                "host only\n"
            );
            assert!(live.listed().await.is_empty());
        },
    )
    .await;
}

// ---------------------------------------------------------------------------------------
// `egress_restricted`, reconnect after a silent drop, reap by name prefix
// ---------------------------------------------------------------------------------------

fn bash_call(command: &str) -> ToolCall {
    ToolCall::Bash(BashParams {
        command: command.into(),
        cwd: None,
        env: BTreeMap::default(),
        timeout_ms: None,
    })
}

/// Every `crabd` process is stopped (SIGSTOP) for 12 s, from inside a tool call: the
/// connections stay open and say nothing, as on a path that silently drops them. The host
/// notices (no pong), the call in flight is lost although it ran, and a later call
/// reconnects to the same daemon with its files and processes intact.
async fn reconnect_after_silence(sb: &Sandbox) -> Result<(), String> {
    sh(sb, "echo marker > /workspace/survives.txt").await;
    let pid = sh(sb, "pgrep -o -x crabd").await;
    let cut_at = Instant::now();
    let in_flight = tokio::time::timeout(
        Duration::from_secs(60),
        sb.call_tool(bash_call(
            "pkill -STOP -x crabd; echo stop=$?; sleep 12; pkill -CONT -x crabd; echo cont=$?",
        )),
    )
    .await;
    match in_flight {
        Ok(Err(
            SandboxError::ConnectionLost(_)
            | SandboxError::Unavailable(_)
            | SandboxError::Timeout { .. },
        )) => {}
        Ok(Err(e)) => return Err(format!("the call in flight failed otherwise: {e}")),
        Ok(Ok(out)) => {
            return Err(format!(
                "the call in flight came back, the connection never dropped: {out:?}"
            ));
        }
        Err(_) => return Err("the call in flight neither failed nor returned in 60 s".into()),
    }
    metric("reconnect_drop_noticed_after_ms", ms(cut_at.elapsed()));

    let mut failed = 0;
    let back = loop {
        match sb
            .call_tool(bash_call("cat /workspace/survives.txt; pgrep -o -x crabd"))
            .await
        {
            Ok(ToolResult::Bash(out)) => break out,
            Ok(other) => return Err(format!("not a bash result: {other:?}")),
            Err(
                e @ (SandboxError::ConnectionLost(_)
                | SandboxError::Unavailable(_)
                | SandboxError::Timeout { .. }),
            ) => {
                failed += 1;
                if cut_at.elapsed() > Duration::from_secs(120) {
                    return Err(format!("no call succeeded after the drop: {e}"));
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(e) => return Err(format!("after the drop: {e}")),
        }
    };
    metric("reconnect_calls_failed_meanwhile", failed);
    metric("reconnect_back_after_ms", ms(cut_at.elapsed()));
    if back.stdout != format!("marker\n{pid}\n") {
        return Err(format!("not the same crabd and files: {back:?}"));
    }
    if sb.control_health() != ControlHealth::Connected {
        return Err(format!("control health is {:?}", sb.control_health()));
    }
    if sb.backend_exited() || sb.is_destroyed() {
        return Err("the sandbox was torn down".into());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: needs SANDCRAB_VERCEL_E2E=1 and provider credentials"]
async fn egress_reconnect_reap() {
    let tweak = |setup: &mut Setup| {
        // A connection without an answer for 6 s is dropped, so a stopped `crabd` is
        // noticed quickly; a reconnect gives up after 5 s and the next call tries again.
        setup.ws = WsTiming {
            ping_interval: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(6),
            ..WsTiming::default()
        };
        setup.reconnect = ReconnectPolicy::new(
            Duration::from_millis(100),
            Duration::from_secs(1),
            Duration::from_secs(5),
        );
    };
    live_test(tweak, |live| async move {
        let config = live
            .config()
            .network(NetworkConfig::egress_restricted(["example.com"]));
        let sb = spawn_timed(&live, "egress", config).await;
        let name = live.backend.sandbox_name(sb.id());

        // The allowlist: the named host over TLS, and nothing else.
        assert_eq!(
            sh(&sb, &format!("{CURL_CODE} https://example.com")).await,
            "200"
        );
        sh_fails(&sb, &format!("{CURL_CODE} https://example.org")).await;
        sh_fails(&sb, &format!("{CURL_CODE} https://www.wikipedia.org")).await;
        // Matching is by TLS SNI, so plain HTTP is blocked even to the allowed host.
        sh_fails(&sb, &format!("{CURL_CODE} http://example.com")).await;
        link_local_unreachable(&sb).await;
        let policy = live
            .client()
            .sandbox(&name)
            .await
            .unwrap()
            .session
            .network_policy
            .unwrap_or_default();
        assert_eq!(policy.mode, "custom");
        assert_eq!(policy.allowed_domains, ["example.com"]);

        // Reconnect after a silent drop, then the reap. A failed reconnect is reported at
        // the end, so one sandbox answers both questions.
        let reconnected = reconnect_after_silence(&sb).await;

        // Reap by name prefix: a restarted server (the same instance id, nothing tracked)
        // finds the sandbox its predecessor left, and stops and deletes it.
        assert_eq!(live.listed().await, std::slice::from_ref(&name));
        let successor = VercelBackend::with_parts(
            live.env.config(),
            live.env.client_config(),
            live.instance.clone(),
        )
        .unwrap();
        let report = successor.reap_orphans().await.expect("reap");
        assert_eq!(report.removed.len(), 1, "{report:?}");
        assert_eq!(report.removed[0].name, name);
        assert!(report.removed[0].was_running);
        assert!(
            report.foreign.is_empty() && report.failed.is_empty(),
            "{report:?}"
        );
        assert!(live.listed().await.is_empty());
        let gone = live.client().sandbox(&name).await.unwrap_err();
        assert!(gone.is_not_found(), "{gone}");

        // The predecessor's handle: its session is gone, which it learns as a backend exit.
        let deadline = Instant::now() + Duration::from_secs(90);
        while !sb.backend_exited() {
            assert!(
                Instant::now() < deadline,
                "the stopped session was never noticed"
            );
            let call = ToolCall::Bash(BashParams {
                command: "true".into(),
                cwd: None,
                env: BTreeMap::default(),
                timeout_ms: None,
            });
            if let Ok(out) = sb.call_tool(call).await {
                panic!("a call ran in a reaped sandbox: {out:?}");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = sb.destroy().await;
        assert!(live.listed().await.is_empty());
        if let Err(why) = reconnected {
            panic!("reconnect after a silent drop: {why}");
        }
    })
    .await;
}

// ---------------------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------------------

/// Stops and deletes every sandbox this suite could have left (`sc-e2e0…`), then shows
/// that none is listed. The workflow runs it last, also after a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live: needs SANDCRAB_VERCEL_E2E=1 and provider credentials"]
async fn zz_cleanup_by_prefix() {
    // Not `LiveEnv`: the cleanup must also run when no `crabd` was built.
    if std::env::var("SANDCRAB_VERCEL_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: set SANDCRAB_VERCEL_E2E=1 to run against real sandboxes");
        return;
    }
    let need = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let mut config = VercelConfig::new(
        need("SANDCRAB_VERCEL_TEAM_ID"),
        need("SANDCRAB_VERCEL_PROJECT_ID"),
    );
    config.api_base = std::env::var("SANDCRAB_VERCEL_API_BASE")
        .ok()
        .filter(|v| !v.is_empty());
    let client = VercelClient::new(
        config
            .client_config_with(Some(&need("SANDCRAB_VERCEL_TOKEN")))
            .expect("the config is valid"),
    )
    .unwrap();
    let removed = sweep(&client, E2E_NAME_PREFIX).await;
    println!("E2E-CLEANUP removed={}", removed.len());
    for name in &removed {
        println!("E2E-CLEANUP removed {name}");
    }
    let left = client.list_by_name_prefix(E2E_NAME_PREFIX).await.unwrap();
    assert!(
        left.is_empty(),
        "still listed after the cleanup: {:?}",
        left.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}
