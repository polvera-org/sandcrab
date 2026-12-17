//! The real [`Host`]: a model at the provider the environment names (the same selection as
//! the command line, [`crate::llm::provider`]), tools in a Sandcrab sandbox on the backend
//! the operator chose, the session's directories mounted at their own paths. With
//! `--host-sandbox` (and only then), tools run in this process instead (`super::local`):
//! the caller owns isolation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_sdk::{HostMount, MountMode, MountPolicy, MountRoot, SandboxConfig, Sandcrab};
use serde_json::json;

use super::rpc::RpcError;
use super::server::{Host, Opened, SessionDirs};
use crate::cli::{AcpArgs, Cli, DEFAULT_TEMPLATE, HOST_SANDBOX_NOTICE};
use crate::engine::SandboxExecutor;
use crate::engine::exec::fake::FakeExecutor;
use crate::llm::LlmClient;
use crate::llm::provider::{
    self, ClientOptions, ProviderArg, ResolveError, ResolvedProvider, WireApi,
};
use crate::session::build_sandcrab_with;

/// Model ids offered as values of the `model` option on the Anthropic API, besides the
/// configured one. Other providers offer the configured one only: their catalogues are
/// theirs. Any other well-formed id is accepted too: the provider decides whether it exists.
pub const KNOWN_MODELS: [&str; 4] = [
    "claude-sonnet-5-5",
    "claude-opus-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
];

/// What `crab acp` runs sessions on.
pub struct SandboxHost {
    cli: Cli,
    fake_executor: bool,
    /// `--host-sandbox`: no sandbox, tools in this process ([`super::local`]).
    host_sandbox: bool,
    /// What `bash` and `process_start` do not inherit in host-sandbox mode: the model keys.
    #[cfg(feature = "host-sandbox")]
    env_remove: Vec<std::ffi::OsString>,
    /// Settled once, when the process starts. A sign-in problem is kept, not fatal: the
    /// client hears it as "authentication required" when it opens a session.
    provider: Result<ResolvedProvider, ResolveError>,
    options: ClientOptions,
    state_root: Option<PathBuf>,
    sessions_dir: Option<PathBuf>,
    /// One `Sandcrab` per open session: its mount policy allows that session's directories
    /// and nothing else.
    live: Mutex<HashMap<String, Arc<Sandcrab>>>,
    /// Set once [`SandboxHost::sweep`] has run.
    swept: tokio::sync::OnceCell<()>,
    /// The operator's bound on what a session may mount (`SANDCRAB_AGENT_ALLOWED_ROOTS`),
    /// canonical. Empty: no bound, the client decides.
    allowed_roots: Vec<PathBuf>,
    /// Whether to start the orphan watcher ([`super::reaper`]).
    orphan_watch: bool,
    /// The pipe to the orphan watcher, once [`SandboxHost::watch`] has run. `None`: not
    /// needed on this backend, or it could not be started.
    lifeline: tokio::sync::OnceCell<Option<super::reaper::Lifeline>>,
    /// Held while a [`SandboxHost::shutdown`] destroys what it took.
    ending: tokio::sync::Mutex<()>,
}

/// No grace between SIGTERM and SIGKILL for a Docker sandbox that is destroyed: a host
/// that stops this process gives it a fraction of a second before it kills it, and a
/// sandbox that is still stopping then is a sandbox left behind. Nothing is lost: the
/// session's directories are host directories, and what ran in the sandbox ends with the
/// session anyway.
const DOCKER_STOP_GRACE: Duration = Duration::ZERO;

/// How long the sweep of a predecessor's sandboxes may take before sessions go on without
/// it.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(30);

impl std::fmt::Debug for SandboxHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxHost")
            .field("backend", &self.cli.backend)
            .field("host_sandbox", &self.host_sandbox)
            // `ResolvedProvider` keeps its key out of `Debug`.
            .field("provider", &self.provider)
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

/// A variable of the process environment, when set ([`crate::names::read`]).
fn env(name: &str) -> Option<String> {
    crate::names::read(name, &|k| std::env::var(k).ok())
}

/// The operator's list of directories sessions may work in, made canonical. A listed
/// directory that does not exist is an error at start: a bound that silently bounds
/// nothing, or everything, is worse than none.
fn allowed_roots(given: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in given.iter().filter(|p| !p.as_os_str().is_empty()) {
        if !p.is_absolute() {
            anyhow::bail!(
                "SANDCRAB_AGENT_ALLOWED_ROOTS: `{}` is not an absolute path",
                p.display()
            );
        }
        match std::fs::canonicalize(p) {
            Ok(c) if c.is_dir() => out.push(c),
            Ok(_) => anyhow::bail!(
                "SANDCRAB_AGENT_ALLOWED_ROOTS: `{}` is not a directory",
                p.display()
            ),
            Err(e) => anyhow::bail!("SANDCRAB_AGENT_ALLOWED_ROOTS: `{}`: {e}", p.display()),
        }
    }
    Ok(out)
}

/// The first of `dirs` (canonical) that is neither one of `allowed` nor inside one.
fn outside_allowed<'a>(allowed: &[PathBuf], dirs: &'a SessionDirs) -> Option<&'a std::path::Path> {
    if allowed.is_empty() {
        return None;
    }
    dirs.all
        .iter()
        .map(|d| d.path.as_path())
        .find(|p| !allowed.iter().any(|root| p.starts_with(root)))
}

/// The sessions directory must be this user's, and writable: sessions are advertised as
/// saved (`loadSession`), and a directory that another OS user created (two users given one
/// state root) would otherwise only show as one logged error per session, long after start.
fn check_sessions_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let hint = "each OS user needs a state root of its own (SANDCRAB_HOME), or its own \
                SANDCRAB_AGENT_SESSIONS_DIR";
    if let Err(e) = crate::store::create_private_dir(dir) {
        anyhow::bail!(
            "cannot create the sessions directory {}: {e}; {hint}",
            dir.display()
        );
    }
    let meta = std::fs::metadata(dir)
        .map_err(|e| anyhow::anyhow!("the sessions directory {}: {e}; {hint}", dir.display()))?;
    let me = rustix::process::getuid().as_raw();
    if meta.uid() != me {
        anyhow::bail!(
            "the sessions directory {} belongs to uid {}, and this process runs as uid {me}: \
             sessions could not be saved; {hint}",
            dir.display(),
            meta.uid()
        );
    }
    // Owned but not writable (a read-only file system, a mode someone changed).
    let probe = dir.join(format!(".write-check-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => anyhow::bail!(
            "the sessions directory {} is not writable: {e}; {hint}",
            dir.display()
        ),
    }
}

impl SandboxHost {
    /// Settles the provider like the command line does (flags, then `SANDCRAB_AGENT_*`, then
    /// the provider's defaults), with one difference: variables are read from the
    /// environment only. A host program hands this process its exact environment, so no
    /// `.env` file is looked for.
    ///
    /// A provider that cannot be settled for another reason than a missing key (an unknown
    /// name, no base URL, no model) is an error here: no session could ever work. So is
    /// `codex`.
    pub fn new(cli: Cli, args: &AcpArgs) -> anyhow::Result<Self> {
        if args.host_sandbox {
            if !cfg!(feature = "host-sandbox") {
                anyhow::bail!(
                    "--host-sandbox is not compiled into this build (cargo feature \
                     `host-sandbox`)"
                );
            }
            crate::cli::check_host_sandbox(&cli, args).map_err(anyhow::Error::msg)?;
            // On every start, before anything else is said: never a quiet mode.
            eprintln!("{HOST_SANDBOX_NOTICE}");
        } else if !args.fake_executor && cli.backend.is_none() {
            anyhow::bail!(
                "no backend selected: pass --backend <{}> before `acp` (or set \
                 SANDCRAB_BACKEND); crab never picks one",
                crate::cli::compiled_backends()
            );
        }
        // The host hands this process its environment: no `.env` file to name.
        crate::session::say_removed_names(None);
        let state_root = match &cli.state_dir {
            Some(d) => Some(d.clone()),
            None => sandcrab_sdk::core::default_state_root().ok(),
        };
        let owned = cli.startup_owned(Some(args))?;
        let sessions_dir = args
            .sessions_dir
            .clone()
            .or_else(|| state_root.as_deref().map(crate::store::sessions_dir))
            .filter(|_| !owned.sessions);
        if let Some(dir) = &sessions_dir {
            check_sessions_dir(dir)?;
        }
        let allowed_roots = allowed_roots(&args.allowed_roots)?;
        // `codex` reuses the ChatGPT sign-in the Codex CLI stored, behind an opt-in that a
        // person gives on a command line, run by run. A host program that starts this
        // process is not that person: refused here, whatever the flags say.
        let named = cli.provider.or_else(|| {
            env(provider::PROVIDER_ENV).and_then(|v| provider::parse_provider(&v).ok())
        });
        if named == Some(ProviderArg::Codex) {
            anyhow::bail!(
                "provider codex is not available in ACP mode: it reuses the Codex CLI's \
                 ChatGPT sign-in, which is an opt-in for interactive use of the command line \
                 only. Use provider openai with an API key ({}=openai, {})",
                provider::PROVIDER_ENV,
                provider::OPENAI_KEY_ENV
            );
        }
        // `chatgpt` reads the sign-in `crab login chatgpt` saved. Not with --host-sandbox:
        // there the tools run as this process, and the sign-in file would be theirs to read.
        if named == Some(ProviderArg::Chatgpt) && args.host_sandbox {
            anyhow::bail!(
                "provider chatgpt is not available with --host-sandbox: the tools would run \
                 as the agent's user and could read the ChatGPT sign-in"
            );
        }
        let chatgpt_file = state_root
            .as_deref()
            .map(|r| crate::llm::siwc::file_in(&r.join("agent")));
        let mut request = cli.provider_request();
        request.chatgpt_file = chatgpt_file.as_deref();
        let provider = match provider::resolve(&request, &env) {
            Err(ResolveError::Invalid(e)) => anyhow::bail!("{e}"),
            other => other,
        };
        match &provider {
            // Anthropic by its own key needs no announcement, as on the command line.
            Ok(p) if p.inferred || p.provider != ProviderArg::Anthropic => {
                eprintln!("crab: {}", p.notice());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("no session can start: {}", auth_message(e)),
        }
        let options = cli.client_options(&env);
        #[cfg(feature = "host-sandbox")]
        let env_remove = model_key_vars(provider.as_ref().ok());
        Ok(Self {
            cli,
            fake_executor: args.fake_executor,
            host_sandbox: args.host_sandbox,
            #[cfg(feature = "host-sandbox")]
            env_remove,
            provider,
            options,
            state_root,
            sessions_dir,
            live: Mutex::default(),
            swept: tokio::sync::OnceCell::new(),
            allowed_roots,
            orphan_watch: !args.no_orphan_watch,
            lifeline: tokio::sync::OnceCell::new(),
            ending: tokio::sync::Mutex::new(()),
        })
    }

    /// Remove the sandboxes that an earlier `crab acp` (or any other Sandcrab process
    /// of this user on this state root) left behind when it was killed before it could
    /// destroy them. Runs once per process; a second call waits for the first.
    ///
    /// Only Docker needs it: a container outlives the process that started it. The backend
    /// labels every container with its owner (uid, pid, boot id, state directory) and
    /// removes only those whose owner is gone ([`sandcrab_sdk::ReapScope::Owned`]). The
    /// microVM backends do the same for their run directories when they are built, and a
    /// libkrun VM ends with its owner anyway.
    ///
    /// Must be over before this process starts a sandbox: the sweep does not know this
    /// process's own sessions, so [`Host::open`] waits for it.
    pub async fn sweep(&self) {
        self.swept
            .get_or_init(|| async {
                // No sandboxes of this process, and none of a predecessor to look for.
                if self.fake_executor || self.host_sandbox {
                    return;
                }
                if tokio::time::timeout(SWEEP_TIMEOUT, self.sweep_docker())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "looking for sandboxes of an earlier process took more than \
                         {SWEEP_TIMEOUT:?}; going on without"
                    );
                }
            })
            .await;
    }

    /// Start the process that removes this one's Docker sandboxes when this one is gone
    /// without having destroyed them ([`super::reaper`]). Once per process; a second call
    /// waits for the first. Must be over before a sandbox is started, so [`Host::open`]
    /// waits for it.
    ///
    /// Not being able to start it is not fatal, and not silent: the operator is told once
    /// that a killed process will leave its sandbox until the next start.
    pub async fn watch(&self) {
        self.lifeline
            .get_or_init(|| async {
                let (Some(state_root), true) = (&self.state_root, self.needs_watch()) else {
                    return None;
                };
                // Absolute: the watcher's working directory is not relied on.
                let crabd = crate::session::crabd_path(&self.cli);
                let crabd = std::path::absolute(&crabd).unwrap_or(crabd);
                match super::reaper::arm(state_root, &crabd, own_start()).await {
                    Ok(lifeline) => {
                        tracing::debug!(watcher = ?lifeline.watcher, "orphan watcher started");
                        Some(lifeline)
                    }
                    Err(e) => {
                        eprintln!(
                            "crab: warning: the orphan watcher could not be started \
                             ({e}): if this process is killed, its sandboxes stay until the \
                             next `crab acp` starts on this state root"
                        );
                        None
                    }
                }
            })
            .await;
    }

    /// Only Docker: a container outlives the process that started it.
    fn needs_watch(&self) -> bool {
        #[cfg(feature = "docker")]
        let docker = self.cli.backend == Some(crate::cli::BackendArg::Docker);
        #[cfg(not(feature = "docker"))]
        let docker = false;
        docker && self.orphan_watch && !self.fake_executor && !self.host_sandbox
    }

    #[cfg(feature = "docker")]
    async fn sweep_docker(&self) {
        if self.cli.backend != Some(crate::cli::BackendArg::Docker) {
            return;
        }
        // Never fatal: a backend that cannot be built says so when a session opens.
        let Ok(sc) = build_sandcrab_with(&self.cli, None, Some(DOCKER_STOP_GRACE)) else {
            return;
        };
        match sc.reap_orphans(sandcrab_sdk::ReapScope::Owned).await {
            Ok(report) if report.containers.is_empty() => {}
            Ok(report) => {
                // Not an error of this run, but the operator should know it happened.
                eprintln!(
                    "crab: removed {} sandbox container(s) that an earlier process left \
                     behind",
                    report.containers.len()
                );
            }
            Err(e) => tracing::warn!("removing the sandboxes of an earlier process: {e}"),
        }
    }

    #[cfg(not(feature = "docker"))]
    #[allow(clippy::unused_async)]
    async fn sweep_docker(&self) {}

    /// Destroy whatever is still up, all at the same time. The safety net behind the
    /// sessions' own teardown.
    pub async fn shutdown(&self) {
        let all: Vec<Arc<Sandcrab>> = {
            let mut live = self.live.lock().expect("lock");
            live.drain().map(|(_, sc)| sc).collect()
        };
        let mut ending = tokio::task::JoinSet::new();
        for sc in all {
            ending.spawn(async move {
                if let Err(e) = sc.shutdown().await {
                    tracing::warn!("sandbox cleanup: {e}");
                }
            });
        }
        // Held while they are destroyed: a second caller (the end of `main`, after a signal
        // started this) finds nothing left to take and waits here until they are gone.
        let _held = self.ending.lock().await;
        while ending.join_next().await.is_some() {}
    }

    fn open_fake(&self) -> Opened {
        let ok = |_: &serde_json::Value| Ok(json!({"ok": true}));
        let exec = FakeExecutor::new()
            .on("file_write", ok)
            .on("file_delete", ok)
            .on("file_move", ok)
            .on("file_edit", |_| Ok(json!({"replacements": 1, "diff": ""})))
            .on("file_read", |i| {
                Ok(json!({"content": format!("content of {}", i["path"].as_str().unwrap_or(""))}))
            });
        Opened {
            exec: Arc::new(exec),
            template: "fake".into(),
            backend: "fake".into(),
            network: "disabled".into(),
            tools: sandcrab_sdk::tool_definitions(),
            host_sandbox: false,
        }
    }

    /// Tools in this process, on the session's directories as they are.
    #[cfg(feature = "host-sandbox")]
    fn open_local(&self, session: &str, dirs: &SessionDirs) -> Opened {
        use super::local::{HOST_BACKEND, LocalExecutor};
        // The values the context budget measures (`prefix::host_sandbox_prefix`).
        let place = super::prefix::host_place();
        Opened {
            exec: Arc::new(LocalExecutor::new(session, dirs, self.env_remove.clone())),
            template: place.template.into(),
            backend: HOST_BACKEND.into(),
            network: place.network.into(),
            tools: place.tools,
            host_sandbox: place.host_owned.isolation,
        }
    }
}

/// Scrub the resolved model key and the standard provider variables from tool children.
/// A host can mark other providers' inherited values as scoped proxy tokens.
/// The same OS user can still read the agent's process environment.
#[cfg(feature = "host-sandbox")]
fn model_key_vars(provider: Option<&ResolvedProvider>) -> Vec<std::ffi::OsString> {
    let proxy_vars = std::env::var("SANDCRAB_HOST_PROXY_KEY_VARS").unwrap_or_default();
    let mut out: Vec<std::ffi::OsString> = [
        provider::ANTHROPIC_KEY_ENV,
        provider::OPENAI_KEY_ENV,
        provider::OPENROUTER_KEY_ENV,
        provider::OPENCODE_KEY_ENV,
        provider::SUBQ_KEY_ENV,
    ]
    .into_iter()
    .filter(|&name| {
        let Some(p) = provider else { return true };
        name == p.provider.default_key_env()
            || name == p.key_env
            || !proxy_vars.split(',').any(|var| var.trim() == name)
    })
    .map(std::ffi::OsString::from)
    .collect();
    if let Some(p) = provider
        && !p.key_env.is_empty()
    {
        let name = std::ffi::OsString::from(&p.key_env);
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if let Some(key) = provider.and_then(|p| p.key.as_ref()) {
        for (name, value) in std::env::vars_os() {
            if value == std::ffi::OsStr::new(key.expose()) && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// When this process started, as its sandboxes' owner labels record it.
fn own_start() -> u64 {
    #[cfg(feature = "docker")]
    {
        sandcrab_sdk::docker::process_start(std::process::id())
    }
    #[cfg(not(feature = "docker"))]
    {
        0
    }
}

/// What the client is told, after "Authentication required: ", when there is nothing to
/// sign in with. Names the variable this process expected, never a value.
fn auth_message(e: &ResolveError) -> String {
    match e {
        ResolveError::MissingKey { provider, key_env } => format!(
            "{key_env} is not set in the agent's environment (the key for provider {})",
            provider.name()
        ),
        ResolveError::NoKey => format!(
            "no API key in the agent's environment: set {}, {}, {} or {}, or name a provider \
             with {}",
            provider::ANTHROPIC_KEY_ENV,
            provider::OPENCODE_KEY_ENV,
            provider::OPENROUTER_KEY_ENV,
            provider::SUBQ_KEY_ENV,
            provider::PROVIDER_ENV
        ),
        ResolveError::NotSignedIn { file } => format!(
            "provider chatgpt: not signed in ({} does not exist): run `crab login chatgpt` \
             as the user the agent runs as, then start the agent again",
            file.display()
        ),
        ResolveError::Invalid(m) => m.clone(),
    }
}

fn mode_of(read_only: bool) -> MountMode {
    if read_only {
        MountMode::ReadOnly
    } else {
        MountMode::ReadWrite
    }
}

#[async_trait]
impl Host for SandboxHost {
    fn default_model(&self) -> String {
        match &self.provider {
            Ok(p) => p.model.clone(),
            // Never used for a request: `llm` refuses first.
            Err(_) => self.cli.model.clone().unwrap_or_default(),
        }
    }

    fn models(&self) -> Vec<String> {
        let first = self.default_model();
        let mut out = vec![first.clone()];
        if matches!(&self.provider, Ok(p) if p.wire == WireApi::AnthropicMessages) {
            out.extend(
                KNOWN_MODELS
                    .into_iter()
                    .filter(|m| *m != first)
                    .map(str::to_owned),
            );
        }
        out
    }

    /// The settled provider with `model` in place of the configured one: a switch of model
    /// keeps the provider, its base URL and its key.
    fn llm(&self, model: &str) -> Result<Arc<dyn LlmClient>, RpcError> {
        let chosen = match &self.provider {
            Ok(p) => ResolvedProvider {
                model: model.to_owned(),
                ..p.clone()
            },
            Err(e) => return Err(RpcError::auth_required(auth_message(e))),
        };
        provider::build_client(&chosen, &self.options)
            .map_err(|e| RpcError::internal(format!("cannot set up the model client: {e}")))
    }

    fn sessions_dir(&self) -> Option<PathBuf> {
        self.sessions_dir.clone()
    }

    async fn open(&self, session: &str, dirs: &SessionDirs) -> Result<Opened, RpcError> {
        if let Some(outside) = outside_allowed(&self.allowed_roots, dirs) {
            return Err(RpcError::invalid_params(format!(
                "`{}` is not inside a directory this agent may work in (the operator's \
                 SANDCRAB_AGENT_ALLOWED_ROOTS)",
                outside.display()
            ))
            .with_data(json!({"kind": "directory_not_allowed"})));
        }
        if self.fake_executor {
            return Ok(self.open_fake());
        }
        #[cfg(feature = "host-sandbox")]
        if self.host_sandbox {
            return Ok(self.open_local(session, dirs));
        }
        self.sweep().await;
        // Before the first sandbox exists: from then on a kill must not leave it.
        self.watch().await;
        let template = self
            .cli
            .template
            .clone()
            .unwrap_or_else(|| DEFAULT_TEMPLATE.to_owned());
        // The session may mount its own directories, with their own modes, and nothing
        // else; never Sandcrab's state (pins, artifacts, journals).
        let roots = dirs
            .mounts
            .iter()
            .map(|d| MountRoot {
                path: d.path.clone(),
                max_mode: mode_of(d.read_only),
            })
            .collect();
        let mut protected: Vec<PathBuf> = self.state_root.iter().cloned().collect();
        protected.extend(self.sessions_dir.iter().cloned());
        let refused = |e: &dyn std::fmt::Display| {
            RpcError::invalid_params(format!("the session's directories cannot be mounted: {e}"))
        };
        let policy = MountPolicy::new(roots, protected).map_err(|e| refused(&e))?;
        let mounts: Vec<HostMount> = dirs
            .mounts
            .iter()
            .map(|d| HostMount::new(d.path.clone(), mode_of(d.read_only)))
            .collect();
        policy.resolve(&mounts, &[]).map_err(|e| refused(&e))?;

        let built = build_sandcrab_with(&self.cli, Some(policy), Some(DOCKER_STOP_GRACE));
        let sc = built.map_err(|e| {
            RpcError::internal(format!("{e:#}")).with_data(json!({"kind": "backend_unavailable"}))
        })?;
        let backend = sc.backend_kind().to_string();
        if !sc.backend_capabilities().supports_host_mounts {
            return Err(RpcError::internal(format!(
                "backend `{backend}` cannot mount a session's directories (no host mounts); \
                 use docker or libkrun"
            ))
            .with_data(json!({"kind": "backend_unavailable"})));
        }
        let manifest = sc.templates().get(&template).map_err(|e| {
            RpcError::internal(format!("template `{template}`: {e}"))
                .with_data(json!({"kind": "template_unavailable"}))
        })?;
        let network = match self.cli.network {
            Some(n) => n.to_string(),
            None => manifest.manifest.network.default_policy.to_string(),
        };

        // The session ends when the client says so, not on a timer.
        let mut config = SandboxConfig::from_template(&template).ttl(None);
        for m in &mounts {
            config = config.host_mount(m.path.clone(), m.mode);
        }
        config.default_cwd = Some(dirs.cwd.clone());
        config.env.extend(self.cli.env.iter().cloned());
        if let Some(n) = self.cli.network {
            config = config.network(n);
        }
        let sc = Arc::new(sc);
        self.live
            .lock()
            .expect("lock")
            .insert(session.to_owned(), sc.clone());
        let (slot, exec) = SandboxExecutor::pending();
        tokio::spawn(async move {
            let spawned = sc.spawn(config).await;
            slot.fulfil(spawned.map_err(|e| format!("{:#}", anyhow::Error::from(e))));
        });
        Ok(Opened {
            exec: Arc::new(exec),
            template,
            backend,
            network,
            tools: sandcrab_sdk::tool_definitions(),
            host_sandbox: false,
        })
    }

    async fn release(&self, session: &str) {
        let sc = self.live.lock().expect("lock").remove(session);
        if let Some(sc) = sc
            && let Err(e) = sc.shutdown().await
        {
            tracing::warn!(session, "sandbox cleanup: {e}");
        }
    }
}

#[cfg(all(test, feature = "host-sandbox"))]
#[test]
fn unresolved_provider_removes_all_standard_keys() {
    let removed = model_key_vars(None);
    for name in [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "OPENCODE_API_KEY",
        "SUBQ_API_KEY",
    ] {
        assert!(removed.contains(&std::ffi::OsString::from(name)));
    }
}
