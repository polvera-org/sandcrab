//! The real [`Host`]: a model at the provider the environment names (the same selection as
//! the command line, [`crate::llm::provider`]), tools in a Sandcrab sandbox on the backend
//! the operator chose, the session's directories mounted at their own paths.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_sdk::{HostMount, MountMode, MountPolicy, MountRoot, SandboxConfig, Sandcrab};
use serde_json::json;

use super::rpc::RpcError;
use super::server::{Host, Opened, SessionDirs};
use crate::cli::{AcpArgs, Cli, DEFAULT_TEMPLATE};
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

/// What `crabagent acp` runs sessions on.
pub struct SandboxHost {
    cli: Cli,
    fake_executor: bool,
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
            // `ResolvedProvider` keeps its key out of `Debug`.
            .field("provider", &self.provider)
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

impl SandboxHost {
    /// Settles the provider like the command line does (flags, then `CRABAGENT_*`, then
    /// the provider's defaults), with one difference: variables are read from the
    /// environment only. A host program hands this process its exact environment, so no
    /// `.env` file is looked for.
    ///
    /// A provider that cannot be settled for another reason than a missing key (an unknown
    /// name, no base URL, no model) is an error here: no session could ever work. So is
    /// `codex`.
    pub fn new(cli: Cli, args: &AcpArgs) -> anyhow::Result<Self> {
        if !args.fake_executor && cli.backend.is_none() {
            anyhow::bail!(
                "no backend selected: pass --backend <{}> before `acp` (or set \
                 SANDCRAB_BACKEND); crabagent never picks one",
                crate::cli::compiled_backends()
            );
        }
        let state_root = match &cli.state_dir {
            Some(d) => Some(d.clone()),
            None => sandcrab_sdk::core::default_state_root().ok(),
        };
        let sessions_dir = args
            .sessions_dir
            .clone()
            .or_else(|| state_root.as_deref().map(crate::store::sessions_dir));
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
        let provider = match provider::resolve(&cli.provider_request(), &env) {
            Err(ResolveError::Invalid(e)) => anyhow::bail!("{e}"),
            other => other,
        };
        match &provider {
            // Anthropic by its own key needs no announcement, as on the command line.
            Ok(p) if p.inferred || p.provider != ProviderArg::Anthropic => {
                eprintln!("crabagent: {}", p.notice());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("no session can start: {}", auth_message(e)),
        }
        let options = cli.client_options(&env);
        Ok(Self {
            cli,
            fake_executor: args.fake_executor,
            provider,
            options,
            state_root,
            sessions_dir,
            live: Mutex::default(),
            swept: tokio::sync::OnceCell::new(),
        })
    }

    /// Remove the sandboxes that an earlier `crabagent acp` (or any other Sandcrab process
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
                if self.fake_executor {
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
                    "crabagent: removed {} sandbox container(s) that an earlier process left \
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

    /// Destroy whatever is still up. The safety net behind the sessions' own teardown.
    pub async fn shutdown(&self) {
        let all: Vec<Arc<Sandcrab>> = {
            let mut live = self.live.lock().expect("lock");
            live.drain().map(|(_, sc)| sc).collect()
        };
        for sc in all {
            if let Err(e) = sc.shutdown().await {
                tracing::warn!("sandbox cleanup: {e}");
            }
        }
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
        }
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
            "no API key in the agent's environment: set {}, {} or {}, or name a provider \
             with {}",
            provider::ANTHROPIC_KEY_ENV,
            provider::OPENCODE_KEY_ENV,
            provider::OPENROUTER_KEY_ENV,
            provider::PROVIDER_ENV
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
        if self.fake_executor {
            return Ok(self.open_fake());
        }
        self.sweep().await;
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
