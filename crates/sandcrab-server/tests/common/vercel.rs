//! A server on the vercel backend against the fake provider: no credentials, no network
//! beyond loopback. Every sandbox is a real `crabd` served in-process behind a real
//! WebSocket (`sandcrab_backend_vercel::testing::guest::CrabdGuest`).
//!
//! The fake's guests share the test host's filesystem, and an ad-hoc mount has one path on
//! the host and in the sandbox. So here **a synced mount's host folder and its copy in the
//! sandbox are the same directory**: it must be empty at create (the guest refuses to
//! import into a folder that holds something), a file written there is "written by the
//! sandbox", and the host tree then counts as changed since the copy in (status `conflict`
//! unless `on_conflict: "overwrite"`). The copy itself is tested where the two sides are
//! apart (`sandcrab-core` sync tests, the SDK's `vercel_fake` with registered workspaces,
//! the live e2e).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sandcrab_backend_vercel::testing::FakeProvider;
use sandcrab_backend_vercel::testing::guest::CrabdGuest;
use sandcrab_backend_vercel::{CrabdDelivery, ImageRef, InstanceId, VercelBackend};
use sandcrab_core::ReconnectPolicy;
use sandcrab_sdk::protocol::api::MountMode;
use sandcrab_sdk::{Sandcrab, SandcrabBuilder, VercelConfig};
use sandcrab_server::{BackendName, MountRootConfig, Server, ServerConfig, ServerError};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::{Client, hello};

pub const IMAGE: &str =
    "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// How the backend is handed to the server.
pub enum Build {
    /// `SandcrabBuilder::vercel(config)`, as `sandcrab server` does: the token from a `0600`
    /// file, the instance id from the state directory.
    Sdk,
    /// The backend built by the test with a short reconnect budget, so a dead sandbox is
    /// found in a fraction of a second (the default budget is 30 s).
    QuickReconnect,
}

/// The provider, its guests, and the directories of one test: `mounts` (a read-write mount
/// root), `tools` (a read-only one), `state`, `templates`.
pub struct VercelEnv {
    pub tmp: tempfile::TempDir,
    /// The resolved temporary directory: mount paths must be free of symlinks.
    pub base: PathBuf,
    pub fake: FakeProvider,
    pub guest: CrabdGuest,
    pub config: VercelConfig,
}

fn sha256_hex(path: &Path) -> String {
    Sha256::digest(fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl VercelEnv {
    pub async fn start() -> Self {
        // `SANDCRAB_TEST_LOG=1 cargo test ... -- --nocapture`: the server's log at debug level.
        if std::env::var_os("SANDCRAB_TEST_LOG").is_some() {
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_test_writer()
                .try_init();
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let guest = CrabdGuest::new();
        let fake = FakeProvider::start_with(Arc::new(guest.clone())).await;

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
        config.sandbox_user = sandcrab_sdk::UserSpec::new(4242, 4242);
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
        for d in ["mounts", "tools"] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        Self {
            tmp,
            base,
            fake,
            guest,
            config,
        }
    }

    /// A new, empty directory under the read-write mount root.
    pub fn mount_dir(&self, name: &str) -> PathBuf {
        let d = self.base.join("mounts").join(name);
        fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn state_dir(&self) -> PathBuf {
        self.base.join("state")
    }

    pub fn server_config(&self) -> ServerConfig {
        ServerConfig {
            socket: Some(self.base.join("sock/server.sock")),
            backend: Some(BackendName::Vercel),
            state_dir: Some(self.state_dir()),
            templates_dirs: vec![self.base.join("templates")],
            mount_roots: vec![
                MountRootConfig {
                    path: self.base.join("mounts"),
                    mode: MountMode::ReadWrite,
                },
                MountRootConfig {
                    path: self.base.join("tools"),
                    mode: MountMode::ReadOnly,
                },
            ],
            ..ServerConfig::default()
        }
    }

    pub fn builder(&self, build: &Build) -> SandcrabBuilder {
        let builder = Sandcrab::builder()
            // Hermetic: never read the host's real pin store.
            .template_pins_dir("/nonexistent/sandcrab-test-pins")
            .ready_timeout(Duration::from_secs(3));
        match build {
            Build::Sdk => builder.vercel(self.config.clone()),
            Build::QuickReconnect => builder.backend(
                VercelBackend::with_parts(
                    self.config.clone(),
                    self.fake.client_config(),
                    InstanceId::parse("00112233aabbccdd").unwrap(),
                )
                .unwrap()
                .with_reconnect_policy(ReconnectPolicy::new(
                    Duration::from_millis(10),
                    Duration::from_millis(40),
                    Duration::from_millis(200),
                )),
            ),
        }
    }

    /// The name of the only sandbox at the provider.
    pub fn only_sandbox(&self) -> String {
        let all = self.fake.sandboxes();
        assert_eq!(all.len(), 1, "{all:?}");
        all[0].name.clone()
    }
}

/// A running server on [`VercelEnv`].
pub struct VercelHarness {
    pub env: VercelEnv,
    pub socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Result<(), ServerError>>>,
}

impl VercelHarness {
    pub async fn new(build: Build) -> Self {
        Self::on(VercelEnv::start().await, build, |_| {}).await
    }

    pub async fn on(env: VercelEnv, build: Build, edit: impl FnOnce(&mut ServerConfig)) -> Self {
        let mut config = env.server_config();
        edit(&mut config);
        let socket = config.socket.clone().unwrap();
        let server = Server::start(config, env.builder(&build), Vec::new())
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(server.run(async move {
            let _ = rx.await;
        }));
        Self {
            env,
            socket,
            stop: Some(tx),
            task: Some(task),
        }
    }

    /// A control connection that said hello at 1.1; returns the hello result too.
    pub async fn client(&self) -> (Client, serde_json::Value) {
        let mut c = Client::connect(&self.socket).await;
        let r = c.ok("server.hello", hello("1.1")).await;
        (c, r)
    }

    pub async fn stop(&mut self) -> Result<(), ServerError> {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap()
    }
}
