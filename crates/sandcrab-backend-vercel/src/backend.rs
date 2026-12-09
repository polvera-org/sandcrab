//! [`VercelBackend`]: the [`RuntimeBackend`] on Vercel Sandbox (design §5.3 to §5.7, §6, §7).
//!
//! # Spawn
//!
//! | Step | What | Provider call |
//! | --- | --- | --- |
//! | 1 | Check the spec ([`VercelBackend::plan`]): every refusal is made here, by name, before anything exists at the provider | none |
//! | 2 | Create, with the network policy and `persistent: false` in the body. The image the provider reports must be the pinned digest | create |
//! | 3 | Upload the `crabd` token and the prepare config, and `crabd` itself in upload mode (checked against its SHA-256 pin first) | file write |
//! | 4 | `crabd prepare` as root (see [Users](#users)): makes one sync root per synced mount, then starts `crabd serve --ws` as the sandbox user and returns | command |
//! | 5 | Dial the port URL over WebSocket, `auth`, `hello`: `crabd` must be this version and list `workspace.sync` | none |
//! | 6 | Return the handle. Core copies the synced mounts in, then calls [`SandboxHandle::seal_read_only`], which runs `crabd seal` as root | command, only with read-only mounts |
//!
//! A step that fails stops and deletes the sandbox before the error is returned, and so does
//! a spawn that is cancelled half-way. The provider's exec API runs `crabd prepare` and
//! `crabd seal` and nothing else: every tool call, process and file goes through `crabd`.
//!
//! # Users
//!
//! The provider runs commands as the image's `USER`: root on Sandcrab's template images
//! (image mode), uid 1000 on the managed images (upload mode). `crabd prepare` and `crabd
//! seal` need root, so they go through the provider's `sudo: true` only when that user is not
//! root ([`VercelConfig::needs_sudo`]); `sudo: true` runs the image's own `sudo`, which the
//! template images do not have. Either way the command user can become root. `crabd serve`,
//! and with it every tool and process, runs as a second user that is not in `sudoers`:
//! [`VercelConfig::sandbox_user`], or the sandbox's own `user`. A caller that names the
//! command user as `user` gets tools that can undo the seal of a read-only mount.
//!
//! # Refused by name
//!
//! Forwards, published ports, `/tmp` options, process limits, secrets, a sandbox without a
//! TTL, a TTL the plan's session limit cannot hold, an odd vCPU count above 1, a memory size
//! that is not 2048 MiB per vCPU, a disk above 64 GB, and a mount that is not delivered by
//! sync (a block-volume workspace). Never a fallback to another backend.
//!
//! # Lifetime
//!
//! The provider session gets `timeout = TTL + 120 s`: Sandcrab destroys at the TTL with time
//! left to sync out, and the provider is the backstop. [`VercelBackend::set_ttl`] extends it.
//! Destroy is stop, then delete: a stopped sandbox stays listed until it is deleted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use sandcrab_core::{
    AuthConnector, BackendCapabilities, BackendKind, BackendStatus, Connector, LifecycleTimings,
    NetworkConfig, NetworkPolicy as SandboxNetwork, NprocScope, PublishedPort, Reconnect,
    ReconnectPolicy, ResolvedMount, ResolvedSpec, Result, RuntimeBackend, SandboxError,
    SandboxHandle, SandboxId, StatusProbe, generate_auth_token, wait_ready,
};
use sandcrab_protocol::init::InitUser;
use sandcrab_protocol::{AuthToken, PrepareConfig, features};
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::ClientConfig as TlsConfig;

use crate::api::{
    Command, CommandOutput, CreateSandbox, NetworkPolicy, SandboxInfo, Status, VercelClient,
};
use crate::config::{ClientConfig, CrabdSource, ImageRef, VercelConfig};
use crate::error::{ErrorKind, VercelError};
use crate::reap::{self, InstanceId, ReapReport, TAG_INSTANCE, TAG_MANAGED};
use crate::ws::{WsConnector, WsTiming, tls_config};
use crate::{BACKEND_NAME, config::valid_vcpus};

/// Added to the TTL for the provider session's timeout: time to sync out at the TTL before
/// the provider stops the session.
pub const TIMEOUT_MARGIN: Duration = Duration::from_secs(120);
/// Memory the provider gives per vCPU, MiB. Not a choice.
pub const MEMORY_MB_PER_VCPU: u64 = 2048;
/// The provider's fixed disk, MiB.
pub const DISK_MB: u64 = 64 * 1024;
/// Ranges `unrestricted` never reaches: link-local, where cloud metadata services live.
pub const DENIED_SUBNETS: &[&str] = &["169.254.0.0/16"];
/// The directory the bootstrap files are extracted to. It belongs to the provider's command
/// user; the sandbox user can read it and cannot change it.
pub const BOOT_DIR: &str = "/tmp/sandcrab-boot";
/// Where a template image for this backend carries `crabd` ([`CrabdSource::Image`]).
pub const IMAGE_CRABD: &str = "/opt/sandcrab/crabd";
/// The `crabd` this backend talks to: `hello.crabd_version` must be exactly this.
pub const EXPECTED_CRABD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The existing directory the bootstrap archive is extracted into, and the name of
/// [`BOOT_DIR`] inside it.
const BOOT_PARENT: &str = "/tmp";
const BOOT_NAME: &str = "sandcrab-boot";
const TOKEN_FILE: &str = "auth-token";
const PREPARE_FILE: &str = "prepare.json";
const CRABD_FILE: &str = "crabd";

/// `crabd prepare` waits up to 10 s for `crabd serve` to listen.
const PREPARE_DEADLINE: Duration = Duration::from_secs(60);
const SEAL_DEADLINE: Duration = Duration::from_secs(60);
/// Connect, `auth` and `hello` right after `crabd prepare` returned.
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// The most of a bootstrap command's output kept in an error.
const OUTPUT_MAX: usize = 2000;

/// What this backend declares (design §5.4).
pub const CAPABILITIES: BackendCapabilities = BackendCapabilities {
    // One Firecracker microVM per sandbox, the provider's documented boundary.
    hardware_isolated: true,
    // Tenants share no host that Sandcrab runs (decision of the owner, 2026-12-02).
    multi_tenant_safe: true,
    supports_snapshots: false,
    // No live sharing in the cloud.
    supports_host_dir_mounts: false,
    supports_forwards: false,
    // Ad-hoc host mounts are served, with `delivery: synced` only (core refuses a live one).
    supports_host_mounts: true,
    supports_tmp_options: false,
    supports_process_limits: false,
    // No host inode exists in the guest.
    mount_identity_checked: false,
    nproc_scope: NprocScope::Sandbox,
    supports_sync: true,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(what: impl Into<String>) -> SandboxError {
    SandboxError::PolicyUnenforceable(what.into())
}

fn backend_error(message: impl Into<String>) -> SandboxError {
    SandboxError::Backend {
        backend: BACKEND_NAME.to_owned(),
        message: message.into(),
    }
}

fn no_ttl() -> SandboxError {
    refused(
        "a sandbox without a TTL (ttl_secs: null) is not supported by the vercel backend: a \
         provider session cannot be unbounded",
    )
}

/// One sandbox at the provider, as the backend tracks it.
#[derive(Debug)]
struct Session {
    /// `sc-<instance>-<sandbox id>`.
    name: String,
    /// `sbx_…`.
    session_id: String,
    /// Taken before the create call, so the session's age is never underestimated.
    started: Instant,
    /// The session timeout the provider has granted, extensions included.
    granted: tokio::sync::Mutex<Duration>,
}

#[derive(Debug)]
struct Shared {
    client: VercelClient,
    live: Mutex<HashMap<SandboxId, Arc<Session>>>,
}

impl Shared {
    async fn remove(&self, id: SandboxId, session: &Session) -> Result<()> {
        lock(&self.live).remove(&id);
        reap::remove(&self.client, &session.name, Some(&session.session_id))
            .await
            .map_err(SandboxError::from)
    }
}

/// Everything a spawn sends, decided before the first call.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The create call.
    pub create: CreateSandbox,
    /// The pinned image; the provider must report this digest back.
    pub image: ImageRef,
    /// What `crabd prepare` gets.
    pub prepare: PrepareConfig,
    /// The provider session's timeout: TTL + [`TIMEOUT_MARGIN`].
    pub timeout: Duration,
}

/// The cloud backend. One per server; cheap to clone.
#[derive(Clone)]
pub struct VercelBackend {
    config: Arc<VercelConfig>,
    crabd: CrabdSource,
    instance: InstanceId,
    shared: Arc<Shared>,
    tls: Arc<TlsConfig>,
    ws_timing: WsTiming,
    reconnect: ReconnectPolicy,
    ready_timeout: Duration,
}

impl fmt::Debug for VercelBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VercelBackend")
            .field("instance", &self.instance)
            .field("project_id", &self.config.project_id)
            .field("region", &self.config.region)
            .field("live", &lock(&self.shared.live).len())
            .finish_non_exhaustive()
    }
}

impl VercelBackend {
    /// Validate `config`, load the token (`token_file`, else the environment) and load or
    /// create the instance id in `state_dir`. Makes no call to the provider.
    pub fn new(config: VercelConfig, state_dir: impl AsRef<Path>) -> Result<Self> {
        let client = config.client_config()?;
        let instance = InstanceId::load_or_create(state_dir.as_ref())?;
        Self::with_parts(config, client, instance)
    }

    /// [`Self::new`] with the client settings and the instance id given: for a caller that
    /// holds the token itself, and for tests against the fake provider (whose
    /// `client_config()` this takes). `config.api_base` and `config.token_file` are not read.
    pub fn with_parts(
        config: VercelConfig,
        client: ClientConfig,
        instance: InstanceId,
    ) -> Result<Self> {
        config.validate()?;
        let crabd = config.crabd_source()?;
        Ok(Self {
            crabd,
            instance,
            shared: Arc::new(Shared {
                client: VercelClient::new(client)?,
                live: Mutex::new(HashMap::new()),
            }),
            tls: tls_config()?,
            ws_timing: WsTiming::default(),
            reconnect: config.reconnect_policy(),
            ready_timeout: DEFAULT_READY_TIMEOUT,
            config: Arc::new(config),
        })
    }

    /// Other WebSocket timing than the default (15 s pings, 45 s idle).
    #[must_use]
    pub fn with_ws_timing(mut self, timing: WsTiming) -> Self {
        self.ws_timing = timing;
        self
    }

    /// How a dropped control connection is opened again (default: 100 ms to 5 s, for 30 s).
    #[must_use]
    pub fn with_reconnect_policy(mut self, policy: ReconnectPolicy) -> Self {
        self.reconnect = policy;
        self
    }

    /// How long the first connect, `auth` and `hello` may take after `crabd prepare`.
    #[must_use]
    pub fn with_ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    #[must_use]
    pub fn config(&self) -> &VercelConfig {
        &self.config
    }

    /// The REST client, for `doctor` (token, project and image checks).
    #[must_use]
    pub fn client(&self) -> &VercelClient {
        &self.shared.client
    }

    #[must_use]
    pub fn instance_id(&self) -> &InstanceId {
        &self.instance
    }

    /// The provider name of sandbox `id`: `sc-<instance id>-<sandbox id>`.
    #[must_use]
    pub fn sandbox_name(&self, id: SandboxId) -> String {
        self.instance.sandbox_name(id)
    }

    /// The longest provider session the configured plan allows.
    #[must_use]
    pub fn max_session(&self) -> Duration {
        Duration::from_secs(self.config.max_session_secs)
    }

    /// The longest TTL this backend can serve: the session limit less [`TIMEOUT_MARGIN`].
    #[must_use]
    pub fn max_ttl(&self) -> Duration {
        self.max_session().saturating_sub(TIMEOUT_MARGIN)
    }

    /// Stop and delete what a predecessor of this server left at the provider: every
    /// sandbox named with this instance id that this process does not track. Sandboxes of
    /// other servers are not listed and not touched. Call it once at start.
    pub async fn reap_orphans(&self) -> Result<ReapReport> {
        let tracked: HashSet<String> = lock(&self.shared.live)
            .values()
            .map(|s| s.name.clone())
            .collect();
        Ok(reap::reap(&self.shared.client, &self.instance, &tracked).await?)
    }

    /// Make the provider session of sandbox `id` last for `ttl` from now (plus
    /// [`TIMEOUT_MARGIN`]). Call it **before** the manager's `set_ttl`, and keep the old TTL
    /// when it fails: core does not tell a backend about a TTL change.
    ///
    /// The session is only ever extended. A shorter TTL needs no call: the manager destroys
    /// the sandbox at the TTL. `None` is refused, as at spawn. A refusal of the provider
    /// (past the plan's limit) is returned as is.
    pub async fn set_ttl(&self, id: SandboxId, ttl: Option<Duration>) -> Result<()> {
        let ttl = ttl.ok_or_else(no_ttl)?;
        let session =
            lock(&self.shared.live)
                .get(&id)
                .cloned()
                .ok_or_else(|| SandboxError::NotFound {
                    kind: "sandbox",
                    id: id.to_string(),
                })?;
        let mut granted = session.granted.lock().await;
        let needed = session.started.elapsed() + ttl + TIMEOUT_MARGIN;
        if needed <= *granted {
            return Ok(());
        }
        if needed > self.max_session() {
            return Err(refused(format!(
                "a TTL of {} s from now needs a provider session of {} s in all, over \
                 max_session_secs = {} of the vercel backend",
                ttl.as_secs(),
                needed.as_secs(),
                self.config.max_session_secs
            )));
        }
        let by = needed - *granted;
        let answer = self
            .shared
            .client
            .extend_timeout(&session.session_id, by)
            .await?;
        // The provider's own number when it gives one.
        *granted = match answer.timeout {
            0 => needed,
            ms => Duration::from_millis(ms),
        };
        Ok(())
    }

    /// The provider session timeout granted to sandbox `id` so far; `None` when this
    /// backend does not track it.
    pub async fn session_timeout(&self, id: SandboxId) -> Option<Duration> {
        let session = lock(&self.shared.live).get(&id).cloned()?;
        let granted = *session.granted.lock().await;
        Some(granted)
    }

    /// The network policy sent in the create call for `network` (design §7).
    #[must_use]
    pub fn network_policy(network: &NetworkConfig) -> NetworkPolicy {
        match network.policy {
            SandboxNetwork::Disabled => NetworkPolicy::DenyAll,
            // Not plain `allow-all`: the provider refuses denied ranges with it, and this
            // form is "everything but".
            SandboxNetwork::Unrestricted => NetworkPolicy::allow_all_except(
                DENIED_SUBNETS.iter().map(|s| (*s).to_owned()).collect(),
            ),
            // An empty list allows nothing, which is what an empty allowlist asks for.
            SandboxNetwork::EgressRestricted => {
                NetworkPolicy::allow_domains(network.allow_domains.clone())
            }
        }
    }

    /// Where `crabd` is in a sandbox of this backend.
    fn crabd_path(&self) -> String {
        match self.crabd {
            CrabdSource::Image => IMAGE_CRABD.to_owned(),
            CrabdSource::Upload { .. } => format!("{BOOT_DIR}/{CRABD_FILE}"),
        }
    }

    /// Check `spec` and decide everything a spawn sends. Makes no call; every refusal of
    /// this backend comes from here.
    pub fn plan(&self, spec: &ResolvedSpec) -> Result<Plan> {
        spec.reject_unsupported(BackendKind::Vercel, &CAPABILITIES)?;
        spec.reject_secrets()?;
        if !spec.ports.is_empty() {
            return Err(refused(
                "published ports are not supported by the vercel backend",
            ));
        }

        let ttl = spec.ttl.ok_or_else(no_ttl)?;
        let timeout = ttl + TIMEOUT_MARGIN;
        if timeout > self.max_session() {
            return Err(refused(format!(
                "a TTL of {} s needs a provider session of {} s (the TTL and {} s to sync out), \
                 over max_session_secs = {} of the vercel backend",
                ttl.as_secs(),
                timeout.as_secs(),
                TIMEOUT_MARGIN.as_secs(),
                self.config.max_session_secs
            )));
        }

        let resources = &spec.resources;
        if !valid_vcpus(resources.vcpu) {
            return Err(refused(format!(
                "vcpu = {}: the vercel backend takes 1 or an even number of vCPUs",
                resources.vcpu
            )));
        }
        let memory_mb = u64::from(resources.vcpu) * MEMORY_MB_PER_VCPU;
        if resources.memory_mb != memory_mb {
            return Err(refused(format!(
                "memory_mb = {} with vcpu = {}: memory is fixed at {MEMORY_MB_PER_VCPU} MiB per \
                 vCPU on the vercel backend; ask for memory_mb = {memory_mb}",
                resources.memory_mb, resources.vcpu
            )));
        }
        if resources.disk_mb > DISK_MB {
            return Err(refused(format!(
                "disk_mb = {}: the disk is a fixed {DISK_MB} MiB on the vercel backend",
                resources.disk_mb
            )));
        }

        let mut sync_roots = Vec::new();
        for mount in spec.mounts.iter().chain(&spec.host_mounts) {
            sync_roots.push(sync_root(mount)?);
        }

        let template_image = self
            .config
            .image(spec.template.name())
            .map_err(|e| SandboxError::Template(e.to_string()))?;
        let image = template_image.image.clone();

        let user = spec.user.unwrap_or(self.config.sandbox_user);
        self.config
            .check_user(user)
            .map_err(|why| refused(format!("sandbox user {user}: {why}")))?;
        let tags: BTreeMap<String, String> = [
            (TAG_MANAGED.to_owned(), "1".to_owned()),
            (TAG_INSTANCE.to_owned(), self.instance.to_string()),
        ]
        .into();

        Ok(Plan {
            create: CreateSandbox {
                name: self.instance.sandbox_name(spec.id),
                image: Some(image.as_str().to_owned()),
                ports: vec![self.config.crabd_port],
                timeout,
                vcpus: resources.vcpu,
                region: Some(self.config.region.clone()),
                network_policy: Self::network_policy(&spec.network),
                tags,
            },
            image,
            prepare: PrepareConfig {
                user: Some(InitUser {
                    uid: user.uid,
                    gid: user.gid,
                    home: None,
                    name: None,
                }),
                listen: format!("0.0.0.0:{}", self.config.crabd_port),
                auth_token_file: format!("{BOOT_DIR}/{TOKEN_FILE}").into(),
                default_cwd: spec.default_cwd.clone(),
                sync_roots,
                // `crabd prepare` clears its environment: the image's `ENV` (`HOME`, `XDG_*`,
                // `PATH`) gets to commands only from here, under the caller's.
                env: template_image.sandbox_env(&spec.env),
                log_file: None,
            },
            timeout,
        })
    }

    /// Upload mode: the local `crabd`, checked against its pin. `None` in image mode.
    async fn crabd_bytes(&self) -> Result<Option<Vec<u8>>> {
        let CrabdSource::Upload { path, sha256 } = &self.crabd else {
            return Ok(None);
        };
        let (path, pin) = (path.clone(), sha256.clone());
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&path).map_err(|e| {
                SandboxError::InvalidConfig(format!("vercel: crabd_path {}: {e}", path.display()))
            })?;
            let actual: String = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if actual != pin {
                return Err(SandboxError::DigestMismatch {
                    image: path.display().to_string(),
                    expected: format!("sha256:{pin}"),
                    actual: format!("sha256:{actual}"),
                });
            }
            Ok(Some(bytes))
        })
        .await
        .map_err(|e| backend_error(format!("reading crabd failed: {e}")))?
    }

    /// Steps 3 to 5 on a created sandbox.
    async fn bootstrap(
        &self,
        spec: &ResolvedSpec,
        plan: &Plan,
        created: &SandboxInfo,
        session: &Arc<Session>,
        crabd: Option<Vec<u8>>,
    ) -> Result<Arc<dyn Connector>> {
        let client = &self.shared.client;

        // The registry must have served the pinned content.
        let reported = created.sandbox.image.as_deref().unwrap_or_default();
        if !plan.image.matches_reported(reported) {
            return Err(SandboxError::DigestMismatch {
                image: plan.image.repository().to_owned(),
                expected: plan.image.digest().to_owned(),
                actual: if reported.is_empty() {
                    "no image reported by the provider".to_owned()
                } else {
                    reported.to_owned()
                },
            });
        }
        let url = created.port_url(self.config.crabd_port).ok_or_else(|| {
            backend_error(format!(
                "the provider gave no port URL for port {}",
                self.config.crabd_port
            ))
        })?;
        let ws = WsConnector::new(url, Arc::clone(&self.tls), self.ws_timing)?;

        let token = generate_auth_token()?;
        let archive = {
            let (token, prepare) = (token.clone(), plan.prepare.clone());
            tokio::task::spawn_blocking(move || {
                bootstrap_archive(&token, &prepare, crabd.as_deref())
            })
            .await
            .map_err(|e| backend_error(format!("packing the bootstrap files failed: {e}")))?
            .map_err(|e| backend_error(format!("packing the bootstrap files failed: {e}")))?
        };
        client
            .write_files(&session.session_id, BOOT_PARENT, archive)
            .await?;
        spec.timings.mark_custom("vercel_uploaded");

        let prepare = privileged(
            Command::new(
                self.crabd_path(),
                [
                    "prepare".to_owned(),
                    "--config".to_owned(),
                    format!("{BOOT_DIR}/{PREPARE_FILE}"),
                ],
            ),
            self.config.needs_sudo(),
        );
        let output = client
            .run_command(&session.session_id, &prepare, PREPARE_DEADLINE)
            .await?;
        check_command("crabd prepare", &output, &token)?;
        spec.timings.mark_custom("vercel_prepared");

        let connector: Arc<dyn Connector> =
            Arc::new(AuthConnector::new(Arc::new(ws), token.clone()));
        let ready = wait_ready(connector.as_ref(), Instant::now() + self.ready_timeout).await?;
        let hello = ready.hello;
        ready.client.close().await;
        if hello.crabd_version != EXPECTED_CRABD_VERSION {
            return Err(backend_error(format!(
                "crabd in the sandbox is version {}, this backend needs {EXPECTED_CRABD_VERSION}",
                hello.crabd_version
            )));
        }
        if !hello.features.iter().any(|f| f == features::WORKSPACE_SYNC) {
            return Err(backend_error(format!(
                "crabd in the sandbox does not list `{}` in its features",
                features::WORKSPACE_SYNC
            )));
        }
        spec.timings.mark_custom("vercel_crabd_ready");
        Ok(connector)
    }
}

/// A lifecycle step that needs root: through the image's `sudo` when the provider's command
/// user is not root, as is ([`VercelConfig::needs_sudo`]). An image without `sudo` answers
/// a `sudo: true` command with `400 executable_not_found`.
fn privileged(command: Command, sudo: bool) -> Command {
    if sudo { command.sudo() } else { command }
}

/// The sync root of one mount, or the refusal of a mount this backend cannot deliver.
fn sync_root(mount: &ResolvedMount) -> Result<PathBuf> {
    if mount.sync.is_none() {
        let why = if mount.backing.is_dir() {
            "is not delivered by sync"
        } else {
            "is a block volume"
        };
        return Err(refused(format!(
            "mount `{}` at `{}` {why}; the vercel backend delivers mounts by sync only, which \
             needs a directory",
            mount.workspace_name,
            mount.guest_path.display()
        )));
    }
    let boot = Path::new(BOOT_DIR);
    if mount.guest_path.starts_with(boot) || boot.starts_with(&mount.guest_path) {
        return Err(SandboxError::InvalidConfig(format!(
            "cannot mount at `{}` on the vercel backend: `{BOOT_DIR}` is reserved",
            mount.guest_path.display()
        )));
    }
    Ok(mount.guest_path.clone())
}

/// The `tar.gz` extracted into [`BOOT_PARENT`]: the directory [`BOOT_NAME`] with the token
/// file, the prepare config and, in upload mode, `crabd`.
fn bootstrap_archive(
    token: &AuthToken,
    prepare: &PrepareConfig,
    crabd: Option<&[u8]>,
) -> std::io::Result<Vec<u8>> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let header = |kind: tar::EntryType, mode: u32, size: usize| {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_size(size as u64);
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        h
    };
    tar.append_data(
        &mut header(tar::EntryType::Directory, 0o755, 0),
        format!("{BOOT_NAME}/"),
        std::io::empty(),
    )?;
    let config = serde_json::to_vec(prepare).map_err(std::io::Error::other)?;
    let mut files: Vec<(&str, u32, &[u8])> = vec![
        (TOKEN_FILE, 0o600, token.expose().as_bytes()),
        (PREPARE_FILE, 0o600, config.as_slice()),
    ];
    if let Some(crabd) = crabd {
        files.push((CRABD_FILE, 0o755, crabd));
    }
    for (name, mode, bytes) in files {
        tar.append_data(
            &mut header(tar::EntryType::Regular, mode, bytes.len()),
            format!("{BOOT_NAME}/{name}"),
            bytes,
        )?;
    }
    let mut gz = tar.into_inner()?;
    gz.flush()?;
    gz.finish()
}

/// A bootstrap command that did not exit 0 is an error that carries its output (risk R15),
/// without the `crabd` token.
fn check_command(what: &str, output: &CommandOutput, token: &AuthToken) -> Result<()> {
    if output.success() {
        return Ok(());
    }
    let tail = |text: &str| -> String {
        let text = text.trim().replace(token.expose(), "[redacted]");
        let skip = text.chars().count().saturating_sub(OUTPUT_MAX);
        text.chars().skip(skip).collect()
    };
    let (stderr, stdout) = (tail(&output.stderr), tail(&output.stdout));
    let mut message = format!("`{what}` in the sandbox exited with {}", output.exit_code);
    for (name, text) in [("stderr", stderr), ("stdout", stdout)] {
        if !text.is_empty() {
            message.push_str(&format!("; {name}: {text}"));
        }
    }
    Err(backend_error(message))
}

/// Removes the sandbox when a spawn ends without a handle: on an error, and when the spawn
/// future is dropped half-way.
struct Cleanup {
    shared: Arc<Shared>,
    id: SandboxId,
    session: Option<Arc<Session>>,
}

impl Cleanup {
    fn disarm(mut self) {
        self.session = None;
    }

    async fn run(mut self) {
        if let Some(session) = self.session.take()
            && let Err(e) = self.shared.remove(self.id, &session).await
        {
            tracing::warn!(
                sandbox = %session.name,
                error = %e,
                "vercel: removing the sandbox of a failed spawn failed; its session ends at the timeout"
            );
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        let (shared, id) = (Arc::clone(&self.shared), self.id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(e) = shared.remove(id, &session).await {
                    tracing::warn!(
                        sandbox = %session.name,
                        error = %e,
                        "vercel: removing the sandbox of a cancelled spawn failed"
                    );
                }
            });
        }
    }
}

#[async_trait]
impl RuntimeBackend for VercelBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Vercel
    }

    fn capabilities(&self) -> BackendCapabilities {
        CAPABILITIES
    }

    /// All three: each is part of the create call, so no sandbox runs with a wider policy
    /// than asked.
    fn enforces_network_policy(&self, _network: &NetworkConfig) -> bool {
        true
    }

    async fn spawn(&self, spec: &ResolvedSpec) -> Result<Box<dyn SandboxHandle>> {
        let plan = self.plan(spec)?;
        // Before anything exists at the provider: a `crabd` that fails its pin creates nothing.
        let crabd = self.crabd_bytes().await?;
        let client = &self.shared.client;

        // Windows in which a sandbox exists at the provider and nothing here tracks it
        // (review L2): this future dropped while the create is in flight; a 5xx answer to a
        // create that went through; and `Shared::remove` when both stop and delete fail. None
        // of them leaks for good, because the create request itself carries the name
        // (`sc-<instance>-<id>`) and the instance tag: whatever exists is found by
        // `reap_orphans` at the next start of a server on this state directory, and until
        // then the provider stops it at the session timeout (TTL + `TIMEOUT_MARGIN`). The
        // cost is bounded spend, never an unbounded or unfindable sandbox. A reap while the
        // server runs would close the windows sooner; it has to know the creates in flight
        // first (ROADMAP).
        let started = Instant::now();
        let created = match client.create(&plan.create).await {
            Ok(created) => created,
            Err(e) => {
                // An answer that was lost in transit may be a sandbox that exists.
                if matches!(
                    e,
                    VercelError::Transport { .. }
                        | VercelError::Timeout { .. }
                        | VercelError::Decode { .. }
                ) {
                    remove_by_name(client, &plan.create.name).await;
                }
                return Err(e.into());
            }
        };
        spec.timings.mark_custom("vercel_created");
        let session = Arc::new(Session {
            name: created.sandbox.name.clone(),
            session_id: created.session.id.clone(),
            started,
            granted: tokio::sync::Mutex::new(plan.timeout),
        });
        lock(&self.shared.live).insert(spec.id, Arc::clone(&session));
        let cleanup = Cleanup {
            shared: Arc::clone(&self.shared),
            id: spec.id,
            session: Some(Arc::clone(&session)),
        };

        match self.bootstrap(spec, &plan, &created, &session, crabd).await {
            Ok(connector) => {
                cleanup.disarm();
                Ok(Box::new(VercelHandle {
                    id: spec.id,
                    shared: Arc::clone(&self.shared),
                    session,
                    connector,
                    crabd: self.crabd_path(),
                    sudo: self.config.needs_sudo(),
                    reconnect: self.reconnect,
                    timings: spec.timings.clone(),
                }))
            }
            Err(e) => {
                cleanup.run().await;
                Err(e)
            }
        }
    }
}

/// Remove a sandbox known only by name: look its session up, then stop and delete.
async fn remove_by_name(client: &VercelClient, name: &str) {
    let session = match client.sandbox(name).await {
        Ok(info) => Some(info.session.id),
        Err(e) if e.is_not_found() => return,
        Err(_) => None,
    };
    if let Err(e) = reap::remove(client, name, session.as_deref()).await {
        tracing::warn!(
            sandbox = name,
            error = %e,
            "vercel: could not confirm that a failed create left no sandbox; the reaper removes it"
        );
    }
}

/// Asks the provider whether the session still exists. Only called when the reconnect
/// budget is spent.
#[derive(Debug)]
struct SessionProbe {
    shared: Arc<Shared>,
    session_id: String,
}

#[async_trait]
impl StatusProbe for SessionProbe {
    async fn status(&self) -> Result<BackendStatus> {
        match self.shared.client.session(&self.session_id).await {
            Ok(info) => Ok(match info.session.status {
                Status::Running => BackendStatus::Running,
                // Stopped on request, or at its timeout.
                Status::Stopped => BackendStatus::Exited,
                Status::Other(_) => BackendStatus::Unknown,
            }),
            // Deleted, or stopped: gone either way.
            Err(e)
                if matches!(
                    e.kind(),
                    Some(ErrorKind::NotFound | ErrorKind::SandboxStopped)
                ) =>
            {
                Ok(BackendStatus::Exited)
            }
            Err(e) => Err(e.into()),
        }
    }
}

struct VercelHandle {
    id: SandboxId,
    shared: Arc<Shared>,
    session: Arc<Session>,
    /// `AuthConnector(WsConnector)`: holds the port URL and the `crabd` token.
    connector: Arc<dyn Connector>,
    crabd: String,
    /// `crabd seal` through the image's `sudo` ([`VercelConfig::needs_sudo`]).
    sudo: bool,
    reconnect: ReconnectPolicy,
    timings: LifecycleTimings,
}

#[async_trait]
impl SandboxHandle for VercelHandle {
    fn id(&self) -> SandboxId {
        self.id
    }

    fn connector(&self) -> Arc<dyn Connector> {
        Arc::clone(&self.connector)
    }

    fn published_ports(&self) -> Vec<PublishedPort> {
        Vec::new()
    }

    fn timings(&self) -> LifecycleTimings {
        self.timings.clone()
    }

    fn reconnect(&self) -> Option<Reconnect> {
        Some(Reconnect {
            policy: self.reconnect,
            probe: Arc::new(SessionProbe {
                shared: Arc::clone(&self.shared),
                session_id: self.session.session_id.clone(),
            }),
        })
    }

    async fn seal_read_only(&self, guest_paths: &[PathBuf]) -> Result<()> {
        if guest_paths.is_empty() {
            return Ok(());
        }
        let mut args = vec!["seal".to_owned()];
        for path in guest_paths {
            let Some(path) = path.to_str() else {
                return Err(SandboxError::InvalidConfig(format!(
                    "cannot seal `{}`: the path is not UTF-8",
                    path.display()
                )));
            };
            args.push(path.to_owned());
        }
        let seal = privileged(Command::new(self.crabd.clone(), args), self.sudo);
        let output = self
            .shared
            .client
            .run_command(&self.session.session_id, &seal, SEAL_DEADLINE)
            .await?;
        if output.success() {
            return Ok(());
        }
        // No token to scrub: `crabd seal` never sees one.
        let stderr: String = output.stderr.trim().chars().take(OUTPUT_MAX).collect();
        Err(backend_error(format!(
            "`crabd seal` in the sandbox exited with {}; stderr: {stderr}",
            output.exit_code
        )))
    }

    async fn destroy(self: Box<Self>) -> Result<()> {
        self.shared.remove(self.id, &self.session).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn token() -> AuthToken {
        AuthToken::from_bytes(&[0xab; sandcrab_protocol::AUTH_TOKEN_BYTES])
    }

    #[test]
    fn bootstrap_archive_holds_the_token_the_config_and_crabd() {
        let prepare = PrepareConfig {
            user: Some(InitUser {
                uid: 1001,
                gid: 1001,
                home: None,
                name: None,
            }),
            listen: "0.0.0.0:7070".into(),
            auth_token_file: format!("{BOOT_DIR}/{TOKEN_FILE}").into(),
            default_cwd: "/workspace".into(),
            sync_roots: vec!["/workspace".into()],
            env: BTreeMap::new(),
            log_file: None,
        };
        for crabd in [None, Some(&b"\x7fELF-not-really"[..])] {
            let bytes = bootstrap_archive(&token(), &prepare, crabd).unwrap();
            assert_eq!(&bytes[..2], &[0x1f, 0x8b]);
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
            let mut seen = Vec::new();
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().to_string_lossy().into_owned();
                let mode = entry.header().mode().unwrap();
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                match path.as_str() {
                    "sandcrab-boot/auth-token" => {
                        assert_eq!(mode, 0o600);
                        assert_eq!(content, token().expose().as_bytes());
                    }
                    "sandcrab-boot/prepare.json" => {
                        assert_eq!(mode, 0o600);
                        let parsed: PrepareConfig = serde_json::from_slice(&content).unwrap();
                        assert_eq!(parsed, prepare);
                    }
                    "sandcrab-boot/crabd" => {
                        assert_eq!(mode, 0o755);
                        assert_eq!(Some(&content[..]), crabd);
                    }
                    "sandcrab-boot/" | "sandcrab-boot" => assert_eq!(mode, 0o755),
                    other => panic!("unexpected entry {other}"),
                }
                seen.push(path);
            }
            assert_eq!(seen.len(), if crabd.is_some() { 4 } else { 3 });
            // Nothing leaves the directory the archive is extracted into.
            assert!(seen.iter().all(|p| p.starts_with("sandcrab-boot")));
        }
    }

    #[test]
    fn a_failed_bootstrap_command_carries_its_output_without_the_token() {
        let ok = CommandOutput {
            id: "cmd_1".into(),
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: None,
        };
        check_command("crabd prepare", &ok, &token()).unwrap();
        let failed = CommandOutput {
            exit_code: 1,
            stderr: format!("crabd prepare: token {} is bad\n", token().expose()),
            stdout: "x".repeat(5000),
            ..ok
        };
        let err = check_command("crabd prepare", &failed, &token())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("exited with 1") && err.contains("is bad"),
            "{err}"
        );
        assert!(!err.contains(token().expose()), "{err}");
        assert!(err.len() < 2 * OUTPUT_MAX + 300, "{}", err.len());
    }

    #[test]
    fn network_modes_map_onto_the_verified_bodies() {
        use serde_json::json;
        assert_eq!(
            VercelBackend::network_policy(&NetworkConfig::disabled()).to_json(),
            json!({"mode": "deny-all"})
        );
        assert_eq!(
            VercelBackend::network_policy(&NetworkConfig::unrestricted()).to_json(),
            json!({"allow": ["*"], "subnets": {"deny": ["169.254.0.0/16"]}})
        );
        assert_eq!(
            VercelBackend::network_policy(&NetworkConfig::egress_restricted([
                "example.com",
                "*.example.org"
            ]))
            .to_json(),
            json!({"allow": ["example.com", "*.example.org"]})
        );
    }

    #[test]
    fn capabilities_are_the_declared_ones() {
        let c = CAPABILITIES;
        assert!(c.hardware_isolated && c.multi_tenant_safe);
        assert!(c.supports_sync && c.supports_host_mounts && c.syncs_workspaces());
        assert!(!c.supports_host_dir_mounts && !c.supports_snapshots && !c.supports_forwards);
        assert!(!c.supports_tmp_options && !c.supports_process_limits);
        assert!(!c.mount_identity_checked);
        assert_eq!(c.nproc_scope, NprocScope::Sandbox);
    }
}
