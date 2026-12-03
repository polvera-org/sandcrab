//! The real [`Host`]: Claude over the Anthropic API, tools in a Sandcrab sandbox on the
//! backend the operator chose, the session's directories mounted at their own paths.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sandcrab_sdk::{HostMount, MountMode, MountPolicy, MountRoot, SandboxConfig, Sandcrab};
use serde_json::json;

use super::rpc::RpcError;
use super::server::{Host, Opened, SessionDirs};
use crate::cli::{AcpArgs, Cli, DEFAULT_TEMPLATE};
use crate::engine::SandboxExecutor;
use crate::engine::exec::fake::FakeExecutor;
use crate::llm::LlmClient;
use crate::llm::anthropic::{AnthropicClient, AnthropicConfig, DEFAULT_MODEL};
use crate::session::build_sandcrab_with;

/// Model ids offered as values of the `model` option, besides the configured one. Any other
/// well-formed id is accepted too: the provider decides whether it exists.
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
    api_key: Option<String>,
    base_url: Option<String>,
    state_root: Option<PathBuf>,
    sessions_dir: Option<PathBuf>,
    /// One `Sandcrab` per open session: its mount policy allows that session's directories
    /// and nothing else.
    live: Mutex<HashMap<String, Arc<Sandcrab>>>,
}

impl std::fmt::Debug for SandboxHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxHost")
            .field("backend", &self.cli.backend)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("sessions_dir", &self.sessions_dir)
            .finish_non_exhaustive()
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

impl SandboxHost {
    /// Reads `ANTHROPIC_API_KEY` and `ANTHROPIC_BASE_URL` from the environment, and only
    /// from there: a host program hands this process its exact environment, so no `.env`
    /// file is looked for.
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
        Ok(Self {
            cli,
            fake_executor: args.fake_executor,
            api_key: env("ANTHROPIC_API_KEY"),
            base_url: env("ANTHROPIC_BASE_URL"),
            state_root,
            sessions_dir,
            live: Mutex::default(),
        })
    }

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
        self.cli
            .model
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL.to_owned())
    }

    fn models(&self) -> Vec<String> {
        let first = self.default_model();
        let mut out = vec![first.clone()];
        for m in KNOWN_MODELS {
            if m != first {
                out.push(m.to_owned());
            }
        }
        out
    }

    fn llm(&self, model: &str) -> Result<Arc<dyn LlmClient>, RpcError> {
        let Some(key) = &self.api_key else {
            return Err(RpcError::auth_required(
                "Authentication required: ANTHROPIC_API_KEY is not set in the agent's environment",
            ));
        };
        let mut cfg = AnthropicConfig::new(key.clone(), model);
        if let Some(n) = self.cli.max_tokens {
            cfg.max_tokens = n;
        }
        cfg.effort.clone_from(&self.cli.effort);
        cfg.fallback = !self.cli.no_fallback;
        if let Some(url) = &self.base_url {
            cfg.base_url.clone_from(url);
        }
        let client = AnthropicClient::new(cfg)
            .map_err(|e| RpcError::internal(format!("cannot set up the model client: {e}")))?;
        Ok(Arc::new(client))
    }

    fn sessions_dir(&self) -> Option<PathBuf> {
        self.sessions_dir.clone()
    }

    async fn open(&self, session: &str, dirs: &SessionDirs) -> Result<Opened, RpcError> {
        if self.fake_executor {
            return Ok(self.open_fake());
        }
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

        let sc = build_sandcrab_with(&self.cli, Some(policy)).map_err(|e| {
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
