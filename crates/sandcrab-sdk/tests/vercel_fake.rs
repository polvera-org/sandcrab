//! The vercel backend through the public SDK, against the fake provider: `.vercel(config)`
//! on the builder, typed tool calls, synced mounts with `Sandbox::sync_out` and
//! `Sandbox::destroy_with`, the TTL that extends the provider session first, and the rule
//! that the backend is only ever the one the caller named.
//!
//! No credentials and no network beyond loopback: the provider is
//! `sandcrab_backend_vercel::testing::FakeProvider`, and every sandbox a real `crabd` served
//! in-process behind a real WebSocket. Its filesystem is the test host's, so every guest
//! path here lies inside the test's temporary directory.
//!
//! ```text
//! cargo test -p sandcrab-sdk --features vercel
//! ```

#![cfg(feature = "vercel")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sandcrab_backend_vercel::api::{CreateSandbox, NetworkPolicy, Op};
use sandcrab_backend_vercel::reap::{TAG_INSTANCE, TAG_MANAGED};
use sandcrab_backend_vercel::testing::FakeProvider;
use sandcrab_backend_vercel::testing::guest::CrabdGuest;
use sandcrab_backend_vercel::{CrabdDelivery, ImageRef};
use sha2::{Digest, Sha256};

use sandcrab_sdk::{
    BackendKind, DestroyOptions, MountMode, SandboxConfig, SandboxError, SandboxId, Sandcrab,
    SandcrabBuilder, SyncOutOptions, SyncStatus, VercelConfig,
};

const IMAGE: &str =
    "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Env {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    fake: FakeProvider,
    config: VercelConfig,
}

fn sha256_hex(path: &Path) -> String {
    Sha256::digest(fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Env {
    async fn start() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let fake = FakeProvider::start_with(Arc::new(CrabdGuest::new())).await;

        // The token comes from a 0600 file, as in a real setup; the environment is not read.
        let token = base.join("token");
        fs::write(&token, FakeProvider::TOKEN).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();

        // Upload mode with a stand-in file: the fake guest only checks that `crabd` was
        // uploaded; the daemon it starts is the in-process one.
        let crabd = base.join("host-crabd");
        fs::write(&crabd, b"stand-in for a static crabd\n").unwrap();

        let mut config = VercelConfig::new(FakeProvider::TEAM_ID, FakeProvider::PROJECT_ID);
        config.api_base = Some(fake.base_url());
        config.token_file = Some(token);
        config.crabd = CrabdDelivery::Upload;
        config.crabd_sha256 = Some(sha256_hex(&crabd));
        config.crabd_path = Some(crabd);
        config
            .images
            .insert("base".into(), ImageRef::parse(IMAGE).unwrap().into());

        let template = base.join("templates/base");
        fs::create_dir_all(&template).unwrap();
        fs::write(template.join("Dockerfile"), "FROM scratch\n").unwrap();
        fs::write(
            template.join("sandcrab.toml"),
            format!(
                "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\n\
                 [resources]\nvcpu = 1\nmemory_mb = 2048\ndisk_mb = 2048\n\n\
                 [workspace]\nworkdir = \"{}\"\n",
                base.join("guest/home").display()
            ),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            base,
            fake,
            config,
        }
    }

    fn builder(&self) -> SandcrabBuilder {
        Sandcrab::builder()
            .state_dir(self.base.join("state"))
            .templates_dir(self.base.join("templates"))
            // Hermetic: never read the host's real pin store.
            .template_pins_dir("/nonexistent/sandcrab-test-pins")
            .ready_timeout(Duration::from_secs(10))
    }

    fn sandcrab(&self) -> Sandcrab {
        self.builder().vercel(self.config.clone()).build().unwrap()
    }

    fn sandbox(&self) -> SandboxConfig {
        SandboxConfig::from_template("base").ttl(Some(Duration::from_secs(600)))
    }

    /// A directory "in the guest".
    fn guest_path(&self, name: &str) -> PathBuf {
        self.base.join("guest").join(name)
    }
}

#[tokio::test]
async fn spawn_tools_sync_out_and_destroy_through_the_sdk() {
    let env = Env::start().await;
    let sc = env.sandcrab();
    assert_eq!(sc.backend_kind(), BackendKind::Vercel);
    let caps = sc.backend_capabilities();
    assert!(caps.hardware_isolated && caps.multi_tenant_safe, "{caps:?}");
    assert!(
        caps.supports_sync && !caps.supports_host_dir_mounts,
        "{caps:?}"
    );
    let backend = sc.vercel_backend().expect("the vercel backend is selected");
    assert_eq!(backend.max_session(), Duration::from_secs(86_400));
    assert_eq!(backend.max_ttl(), Duration::from_secs(86_400 - 120));

    let ws = sc.workspaces();
    ws.create("proj").unwrap();
    ws.put_file("proj", "a.txt", b"from the host\n").unwrap();
    let mount = env.guest_path("ws");

    let sb = sc
        .spawn(
            env.sandbox()
                .mount("proj", &mount, MountMode::ReadWrite)
                .label("run", "r1"),
        )
        .await
        .unwrap();
    assert_eq!(sb.backend(), BackendKind::Vercel);
    assert_eq!(env.fake.sandboxes().len(), 1);
    let name = backend.sandbox_name(sb.id());
    assert!(env.fake.sandbox(&name).is_some(), "{name}");

    // Typed tools run in the guest, on the copy that was synced in.
    let out = sb
        .bash("cat a.txt && echo made in the sandbox > b.txt")
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert_eq!(out.stdout, "from the host\n");
    assert!(
        sb.file_read("b.txt")
            .await
            .unwrap()
            .content
            .contains("made in the sandbox")
    );
    // Not live: the host has not seen it yet.
    assert!(ws.read_file("proj", "b.txt").is_err());

    // On demand: copied back, and the sandbox keeps running.
    let report = sb.sync_out(SyncOutOptions::default()).await.unwrap();
    assert!(report.all_synced(), "{report:?}");
    assert_eq!(report.mounts.len(), 1);
    assert_eq!(report.mounts[0].guest_path, mount);
    assert_eq!(report.mounts[0].status, SyncStatus::Synced);
    assert_eq!(
        ws.read_file("proj", "b.txt").unwrap(),
        b"made in the sandbox\n"
    );
    assert!(!sb.is_destroyed());

    // A destroy that skips the sync discards what came after.
    sb.bash("echo discarded > c.txt").await.unwrap();
    sb.destroy_with(DestroyOptions::skip_sync()).await.unwrap();
    assert!(ws.read_file("proj", "c.txt").is_err());
    assert!(env.fake.sandboxes().is_empty());
    assert!(sc.list_sandboxes().is_empty());

    // The plain destroy copies back first. (Another guest path: the fake's guests share
    // this host's filesystem, where the first sandbox's tree is still lying.)
    let sb = sc
        .spawn(
            env.sandbox()
                .mount("proj", env.guest_path("ws2"), MountMode::ReadWrite),
        )
        .await
        .unwrap();
    sb.bash("echo last words > d.txt").await.unwrap();
    sb.destroy().await.unwrap();
    assert_eq!(ws.read_file("proj", "d.txt").unwrap(), b"last words\n");
    assert!(env.fake.sandboxes().is_empty());
}

#[tokio::test]
async fn a_ttl_change_extends_the_provider_session_before_the_ttl() {
    let env = Env::start().await;
    let sc = env.sandcrab();
    let sb = sc.spawn(env.sandbox()).await.unwrap();
    let name = sc.vercel_backend().unwrap().sandbox_name(sb.id());
    let at_provider = || Duration::from_millis(env.fake.sandbox(&name).unwrap().timeout_ms);
    assert_eq!(at_provider(), Duration::from_secs(720));

    // Longer: one provider call, then the manager's TTL.
    sb.set_ttl(Some(Duration::from_secs(3600))).await.unwrap();
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);
    assert!(
        at_provider() >= Duration::from_secs(3720),
        "{:?}",
        at_provider()
    );
    assert!(sb.info().expires_in.unwrap() > Duration::from_secs(3500));

    // Shorter, by id: no provider call, the manager destroys at the TTL.
    sc.set_ttl(sb.id(), Some(Duration::from_secs(900)))
        .await
        .unwrap();
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);
    let ttl = sb.info().expires_in.unwrap();
    assert!(ttl <= Duration::from_secs(900), "{ttl:?}");

    // What the backend refuses leaves the TTL as it was: no TTL at all, and one past the
    // session limit.
    let err = sb.set_ttl(None).await.unwrap_err();
    assert!(matches!(err, SandboxError::PolicyUnenforceable(_)), "{err}");
    let err = sc
        .set_ttl(sb.id(), Some(Duration::from_secs(86_400)))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_session_secs"), "{err}");
    let after = sb.info().expires_in.expect("the TTL is still there");
    assert!(after <= Duration::from_secs(900), "{after:?}");
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);

    // Core's own refusals come first and cost no provider call.
    let err = sb.set_ttl(Some(Duration::ZERO)).await.unwrap_err();
    assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err}");
    let id = sb.id();
    sb.destroy().await.unwrap();
    let err = sc
        .set_ttl(id, Some(Duration::from_secs(60)))
        .await
        .unwrap_err();
    assert!(matches!(err, SandboxError::NotFound { .. }), "{err}");
    assert_eq!(env.fake.count(Op::ExtendTimeout), 1);
}

#[tokio::test]
async fn what_the_backend_cannot_do_is_refused_not_downgraded() {
    let env = Env::start().await;
    let sc = env.sandcrab();
    // No TTL, a published port, a forward: each refused, nothing created.
    for config in [
        env.sandbox().ttl(None),
        env.sandbox().port(8080),
        env.sandbox().forward(5432),
    ] {
        let err = sc.spawn(config).await.unwrap_err();
        assert!(matches!(err, SandboxError::PolicyUnenforceable(_)), "{err}");
    }
    assert!(env.fake.sandboxes().is_empty());
    assert_eq!(env.fake.count(Op::Create), 0);
}

#[tokio::test]
async fn vercel_is_selected_by_name_and_is_never_a_fallback() {
    let env = Env::start().await;

    // No backend named: an error that lists the choices, and no call to the provider.
    let err = env.builder().build().unwrap_err();
    assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err}");
    assert!(err.to_string().contains(".vercel(..)"), "{err}");

    // Named, but without a usable token: an error about the credentials. Nothing else is
    // tried in its place.
    let mut config = env.config.clone();
    config.token_file = Some(env.base.join("no-such-token"));
    let err = env.builder().vercel(config).build().unwrap_err();
    assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err}");
    assert!(err.to_string().contains("vercel credentials"), "{err}");

    // An invalid table is refused before the token is looked at.
    let mut config = env.config.clone();
    config.crabd_sha256 = None;
    let err = env.builder().vercel(config).build().unwrap_err();
    assert!(err.to_string().contains("crabd_sha256"), "{err}");

    // It is hardware isolated, so that gate passes; and it reports itself as what it is.
    let sc = env
        .builder()
        .vercel(env.config.clone())
        .require_hardware_isolation(true)
        .build()
        .unwrap();
    assert_eq!(sc.backend_kind(), BackendKind::Vercel);
    assert!(
        env.fake.requests().is_empty(),
        "build makes no provider call"
    );

    // Another backend's instance has no vercel backend behind it.
    let other = env
        .builder()
        .backend(sandcrab_core::testing::FakeBackend::new())
        .build()
        .unwrap();
    assert!(other.vercel_backend().is_none());
    let err = other.reap_vercel_orphans().await.unwrap_err();
    assert!(matches!(err, SandboxError::InvalidConfig(_)), "{err}");
    assert!(env.fake.requests().is_empty());
}

#[tokio::test]
async fn reaping_removes_a_predecessors_sandboxes_and_keeps_the_tracked_one() {
    let env = Env::start().await;
    let sc = env.sandcrab();
    let backend = sc.vercel_backend().unwrap();
    let sb = sc.spawn(env.sandbox()).await.unwrap();
    let tracked = backend.sandbox_name(sb.id());

    // What a predecessor on this state directory left behind.
    let leftover = backend.sandbox_name(SandboxId::new());
    env.fake
        .client()
        .create(&CreateSandbox {
            name: leftover.clone(),
            image: Some(IMAGE.to_owned()),
            ports: vec![7070],
            timeout: Duration::from_secs(720),
            vcpus: 1,
            region: None,
            network_policy: NetworkPolicy::DenyAll,
            tags: [
                (TAG_MANAGED.to_owned(), "1".to_owned()),
                (
                    TAG_INSTANCE.to_owned(),
                    backend.instance_id().as_str().to_owned(),
                ),
            ]
            .into(),
        })
        .await
        .unwrap();
    assert_eq!(env.fake.sandboxes().len(), 2);

    let report = sc.reap_vercel_orphans().await.unwrap();
    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert_eq!(report.removed[0].name, leftover);
    assert_eq!(report.tracked, 1);
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(env.fake.sandbox(&leftover).is_none());
    assert!(env.fake.sandbox(&tracked).is_some());

    // A second instance on the same state directory has the same instance id.
    let again = env.sandcrab();
    assert_eq!(
        again.vercel_backend().unwrap().instance_id().as_str(),
        backend.instance_id().as_str()
    );
    sb.destroy().await.unwrap();
    assert!(env.fake.sandboxes().is_empty());
}
