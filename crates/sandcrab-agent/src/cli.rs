//! Command-line interface and argument parsers.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use sandcrab_sdk::{MountMode, NetworkPolicy, WorkspaceMount};

use crate::llm::provider::{
    self, ClientOptions, ProviderArg, ProviderRequest, WireApi, parse_provider, parse_wire_api,
};

/// Runtime backends this binary knows about. Only compiled ones parse successfully (same
/// gating as the `sandcrab` CLI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendArg {
    /// Docker: hardened containers on the shared host kernel (not hardware isolated).
    #[cfg(feature = "docker")]
    Docker,
    /// Firecracker microVMs: hardware isolated, needs /dev/kvm.
    #[cfg(all(feature = "firecracker", target_os = "linux"))]
    Firecracker,
    /// libkrun microVMs: hardware isolated (Hypervisor.framework / KVM).
    #[cfg(all(
        feature = "libkrun",
        any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
    ))]
    Libkrun,
}

impl BackendArg {
    /// The `--backend` value.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "docker")]
            Self::Docker => "docker",
            #[cfg(all(feature = "firecracker", target_os = "linux"))]
            Self::Firecracker => "firecracker",
            #[cfg(all(
                feature = "libkrun",
                any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
            ))]
            Self::Libkrun => "libkrun",
        }
    }
}

/// Is the firecracker backend compiled into this binary?
pub const FIRECRACKER_COMPILED: bool = cfg!(all(feature = "firecracker", target_os = "linux"));

/// Is the libkrun backend compiled into this binary?
pub const LIBKRUN_COMPILED: bool = cfg!(all(
    feature = "libkrun",
    any(
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )
));

/// Backends compiled into this binary (for messages).
#[must_use]
pub fn compiled_backends() -> String {
    let names: Vec<&str> = [
        (cfg!(feature = "docker"), "docker"),
        (FIRECRACKER_COMPILED, "firecracker"),
        (LIBKRUN_COMPILED, "libkrun"),
    ]
    .into_iter()
    .filter_map(|(on, n)| on.then_some(n))
    .collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

pub fn parse_backend(s: &str) -> Result<BackendArg, String> {
    match s {
        #[cfg(feature = "docker")]
        "docker" | "docker-dev" => Ok(BackendArg::Docker),
        #[cfg(not(feature = "docker"))]
        "docker" | "docker-dev" => Err(format!(
            "backend `{s}` is not compiled into this build (cargo feature `docker`; \
             available: {})",
            compiled_backends()
        )),
        #[cfg(all(feature = "firecracker", target_os = "linux"))]
        "firecracker" | "fc" => Ok(BackendArg::Firecracker),
        #[cfg(not(all(feature = "firecracker", target_os = "linux")))]
        "firecracker" | "fc" => Err(format!(
            "backend `{s}` is not compiled into this build (Linux only, cargo feature \
             `firecracker`; available: {})",
            compiled_backends()
        )),
        #[cfg(all(
            feature = "libkrun",
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        ))]
        "libkrun" | "krun" => Ok(BackendArg::Libkrun),
        #[cfg(not(all(
            feature = "libkrun",
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        )))]
        "libkrun" | "krun" => Err(format!(
            "backend `{s}` is not compiled into this build (macOS aarch64 and Linux only, \
             cargo feature `libkrun`; available: {})",
            compiled_backends()
        )),
        "cloud-hypervisor" => Err(format!(
            "backend `{s}` is not available in sandcrab-agent yet (available: {})",
            compiled_backends()
        )),
        other => Err(format!(
            "unknown backend `{other}` (available: {})",
            compiled_backends()
        )),
    }
}

/// The backend the command line uses when none is given and none is saved: libkrun on
/// Apple Silicon macOS, Docker elsewhere (when compiled in). Stated at start, and never a
/// fallback: a default that is not ready ends the run.
#[cfg(all(feature = "libkrun", target_os = "macos", target_arch = "aarch64"))]
pub fn platform_default_backend() -> Result<BackendArg, String> {
    Ok(BackendArg::Libkrun)
}

/// The backend the command line uses when none is given and none is saved: libkrun on
/// Apple Silicon macOS, Docker elsewhere (when compiled in). Stated at start, and never a
/// fallback: a default that is not ready ends the run.
#[cfg(all(
    feature = "docker",
    not(all(feature = "libkrun", target_os = "macos", target_arch = "aarch64"))
))]
pub fn platform_default_backend() -> Result<BackendArg, String> {
    Ok(BackendArg::Docker)
}

/// The backend the command line uses when none is given and none is saved: libkrun on
/// Apple Silicon macOS, Docker elsewhere (when compiled in). This build has neither.
#[cfg(not(any(
    feature = "docker",
    all(feature = "libkrun", target_os = "macos", target_arch = "aarch64")
)))]
pub fn platform_default_backend() -> Result<BackendArg, String> {
    Err(format!(
        "this build has no default backend: pass --backend <{}>",
        compiled_backends()
    ))
}

/// Where the backend of a run came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSource {
    /// `--backend` or `SANDCRAB_BACKEND`.
    Flag,
    /// `sandcrab-agent config set backend`.
    Saved,
    /// [`platform_default_backend`].
    PlatformDefault,
}

impl BackendSource {
    /// For the start-up line.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Flag => "chosen with --backend / SANDCRAB_BACKEND",
            Self::Saved => "saved default; `sandcrab-agent config unset backend` drops it",
            Self::PlatformDefault => {
                "the default on this platform; --backend or `sandcrab-agent config set backend` \
                 changes it"
            }
        }
    }
}

/// The backend of a command-line run: `--backend` (or its variable), else the saved
/// default, else [`platform_default_backend`].
pub fn choose_backend(
    given: Option<BackendArg>,
    saved: Option<&str>,
) -> Result<(BackendArg, BackendSource), String> {
    if let Some(b) = given {
        return Ok((b, BackendSource::Flag));
    }
    if let Some(s) = saved {
        return parse_backend(s)
            .map(|b| (b, BackendSource::Saved))
            .map_err(|e| format!("saved default backend: {e}"));
    }
    platform_default_backend().map(|b| (b, BackendSource::PlatformDefault))
}

/// The working directory when none is given: the first read-write mount, else the first
/// mount. `None`: no mounts (the template's directory).
#[must_use]
pub fn default_cwd(mounts: &[WorkspaceMount]) -> Option<String> {
    mounts
        .iter()
        .find(|m| m.mode == MountMode::ReadWrite)
        .or_else(|| mounts.first())
        .map(|m| m.guest_path.display().to_string())
}

/// `<workspace>:<guest_path>[:rw|ro]`.
pub fn parse_mount(s: &str) -> Result<WorkspaceMount, String> {
    WorkspaceMount::parse_spec(s).map_err(|e| e.to_string())
}

/// A host directory to register as a workspace on the fly and mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMount {
    pub host: PathBuf,
    pub guest: PathBuf,
    pub mode: MountMode,
}

/// `<host_dir>:<guest_path>[:ro|rw]` (default **ro**).
pub fn parse_mount_host(s: &str) -> Result<HostMount, String> {
    let parts: Vec<&str> = s.split(':').collect();
    let (host, guest, mode) = match parts.as_slice() {
        [h, g] => (*h, *g, MountMode::ReadOnly),
        [h, g, "ro"] => (*h, *g, MountMode::ReadOnly),
        [h, g, "rw"] => (*h, *g, MountMode::ReadWrite),
        [_, _, m] => return Err(format!("mount mode `{m}` must be ro or rw")),
        _ => return Err(format!("`{s}` must be <host_dir>:<guest_path>[:ro|rw]")),
    };
    if host.is_empty() {
        return Err(format!("`{s}`: empty host directory"));
    }
    if !guest.starts_with('/') {
        return Err(format!("`{s}`: guest path must be absolute"));
    }
    Ok(HostMount {
        host: PathBuf::from(host),
        guest: PathBuf::from(guest),
        mode,
    })
}

/// A `--rw` / `--ro` value: a host directory and, optionally, where to mount it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirMount {
    pub host: PathBuf,
    /// `None`: [`DEFAULT_DIR_MOUNT_ROOT`]`/<directory name>`.
    pub guest: Option<PathBuf>,
}

/// Where `--rw` / `--ro` directories are mounted when no guest path is given.
pub const DEFAULT_DIR_MOUNT_ROOT: &str = "/work";

/// `<host_dir>[:<guest_path>]`. The mode comes from the flag, not from the value.
pub fn parse_dir_mount(s: &str) -> Result<DirMount, String> {
    let (host, guest) = match s.rsplit_once(':') {
        None => (s, None),
        Some((_, "ro" | "rw")) => {
            return Err(format!(
                "`{s}`: the mode comes from the flag (--rw or --ro); write <host_dir>[:<guest_path>]"
            ));
        }
        Some((h, g)) if g.starts_with('/') => (h, Some(g)),
        Some((_, g)) => return Err(format!("`{s}`: guest path `{g}` must be absolute")),
    };
    if host.is_empty() {
        return Err(format!("`{s}`: empty host directory"));
    }
    Ok(DirMount {
        host: PathBuf::from(host),
        guest: guest.map(PathBuf::from),
    })
}

/// Turn `--rw` / `--ro` into host mounts, after `explicit` (the `--mount-host` ones): every
/// directory must exist, and no two host mounts may share a guest path. `--rw` comes before
/// `--ro`, each in command-line order.
pub fn resolve_dir_mounts(
    explicit: &[HostMount],
    rw: &[DirMount],
    ro: &[DirMount],
) -> Result<Vec<HostMount>, String> {
    // (mount, how the user wrote it)
    let mut out: Vec<(HostMount, String)> = explicit
        .iter()
        .map(|m| (m.clone(), format!("--mount-host {}", m.host.display())))
        .collect();
    let dirs = rw
        .iter()
        .map(|d| (d, "--rw", MountMode::ReadWrite))
        .chain(ro.iter().map(|d| (d, "--ro", MountMode::ReadOnly)));
    for (d, flag, mode) in dirs {
        let shown = format!("{flag} {}", d.host.display());
        match std::fs::metadata(&d.host) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{shown}: not a directory")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("{shown}: no such directory"));
            }
            Err(e) => return Err(format!("{shown}: {e}")),
        }
        let guest = match &d.guest {
            Some(g) => g.clone(),
            None => {
                // The name of the directory itself, also for `.` or a symlink.
                let name = std::fs::canonicalize(&d.host)
                    .ok()
                    .and_then(|c| c.file_name().map(|n| n.to_owned()));
                let Some(name) = name else {
                    return Err(format!(
                        "{shown}: the directory has no name to mount it under; give a guest \
                         path, e.g. `{shown}:{DEFAULT_DIR_MOUNT_ROOT}/root`"
                    ));
                };
                Path::new(DEFAULT_DIR_MOUNT_ROOT).join(name)
            }
        };
        if let Some((_, other)) = out.iter().find(|(m, _)| m.guest == guest) {
            return Err(format!(
                "{shown}: guest path `{}` is already used by {other}; give one of them its \
                 own, e.g. `{flag} {}:{}-2`",
                guest.display(),
                d.host.display(),
                guest.display()
            ));
        }
        out.push((
            HostMount {
                host: d.host.clone(),
                guest,
                mode,
            },
            shown,
        ));
    }
    Ok(out.into_iter().map(|(m, _)| m).collect())
}

/// `KEY=VALUE`.
pub fn parse_env(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("env `{s}` must be KEY=VALUE"))?;
    if k.is_empty() {
        return Err(format!("env `{s}` has an empty name"));
    }
    Ok((k.to_owned(), v.to_owned()))
}

pub fn parse_network(s: &str) -> Result<NetworkPolicy, String> {
    s.parse()
        .map_err(|e: sandcrab_sdk::SandboxError| e.to_string())
}

/// `1`, `true`, `yes`, `on` (case-insensitive).
#[must_use]
pub fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Workspace name for a registered host dir: `host-<basename>`.
#[must_use]
pub fn host_workspace_name(dir: &Path) -> String {
    let base = dir
        .file_name()
        .map(|b| b.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let slug: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "root" } else { slug };
    format!("host-{slug}").chars().take(56).collect()
}

/// Template used when none is given (and none is stored with a resumed session).
pub const DEFAULT_TEMPLATE: &str = "ts-dev";

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Serve the Responses API over a local HTTP listener.
    Serve(ServeArgs),
    /// List, title, or delete stored sessions.
    Sessions(SessionsArgs),
    /// Serve the Agent Client Protocol (v1) on stdin / stdout for a host program: one
    /// sandbox per session, mounts from the session's directories. Backend, template, model
    /// and state root come from the top-level flags or their environment variables.
    Acp(AcpArgs),
    /// Internal: started by `sandcrab-agent acp` on the Docker backend. Waits until the process
    /// that started it is gone (the end of the pipe on stdin), then removes the sandboxes
    /// that process left.
    #[command(name = "reap-on-exit", hide = true)]
    ReapOnExit(ReaperArgs),
    /// Show the saved defaults of the command line (backend, provider, model per provider,
    /// the providers with a saved key), or change one. `sandcrab-agent acp` does not use them.
    Config(ConfigArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ServeArgs {
    #[arg(long, env = "SANDCRAB_AGENT_SERVE_SOCKET", conflicts_with = "listen")]
    pub socket: Option<PathBuf>,
    #[arg(long, env = "SANDCRAB_AGENT_SERVE_LISTEN")]
    pub listen: Option<std::net::SocketAddr>,
    #[arg(long, env = "SANDCRAB_AGENT_SERVE_TOKEN", hide_env_values = true, value_parser = parse_serve_token, conflicts_with = "bearer_token_file")]
    pub bearer_token: Option<provider::Secret>,
    #[arg(long)]
    pub bearer_token_file: Option<PathBuf>,
    #[arg(long, env = "SANDCRAB_AGENT_ALLOWED_ROOTS", value_delimiter = ':')]
    pub allowed_roots: Vec<PathBuf>,
    #[arg(long, env = "SANDCRAB_AGENT_SESSIONS_DIR")]
    pub sessions_dir: Option<PathBuf>,
    #[arg(
        long,
        env = "SANDCRAB_AGENT_SANDBOX_IDLE_TIMEOUT_SECS",
        default_value_t = 300
    )]
    pub sandbox_idle_timeout: u64,
    #[arg(
        long,
        env = "SANDCRAB_AGENT_CALLER_TOOL_TIMEOUT_SECS",
        default_value_t = 300
    )]
    pub caller_tool_timeout: u64,
    /// Close a live session after this many seconds without a turn (`0`: never). The
    /// next request for it resumes it from its journal.
    #[arg(
        long,
        env = "SANDCRAB_AGENT_SESSION_IDLE_TIMEOUT_SECS",
        default_value_t = 300
    )]
    pub session_idle_timeout: u64,
    #[arg(long, hide = true)]
    pub fake_executor: bool,
    #[arg(long, hide = true)]
    pub no_orphan_watch: bool,
}

fn parse_serve_token(value: &str) -> Result<provider::Secret, String> {
    Ok(provider::Secret::new(value))
}

/// Flags of `sandcrab-agent sessions`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub action: Option<SessionsAction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum SessionsAction {
    /// List stored sessions, newest first.
    List,
    /// Set or clear a stored session's title.
    Title {
        id: String,
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        title: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Delete a stored session and its events.
    Delete { id: String },
}

/// Flags of `sandcrab-agent config`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: Option<ConfigAction>,
}

/// `sandcrab-agent config set|unset`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ConfigAction {
    /// Save a default: `backend <docker|libkrun|firecracker>` or `provider <name>`.
    Set { key: ConfigKey, value: String },
    /// Drop a saved default.
    Unset { key: ConfigKey },
}

/// What `sandcrab-agent config set` can save (models: `/model`; keys: `/login`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ConfigKey {
    HostOwned,
    Backend,
    Provider,
}

/// Flags of the internal `sandcrab-agent reap-on-exit`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ReaperArgs {
    /// Pid of the process whose sandboxes are removed once it is gone.
    #[arg(long)]
    pub owner_pid: u32,
    /// When that process started (clock ticks since boot; 0: unknown).
    #[arg(long, default_value_t = 0)]
    pub owner_start: u64,
}

/// Flags of `sandcrab-agent acp`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct AcpArgs {
    /// The mode a session starts in: `ask` (the client approves commands and file changes)
    /// or `auto` (no questions).
    #[arg(long, env = "SANDCRAB_AGENT_ACP_MODE", default_value = "ask", value_parser = ["ask", "auto"])]
    pub mode: String,

    /// Seconds the client has to answer a permission request before the call is refused.
    #[arg(
        long,
        env = "SANDCRAB_AGENT_PERMISSION_TIMEOUT_SECS",
        default_value_t = 600
    )]
    pub permission_timeout_secs: u64,

    /// Seconds `session/new` waits for the session's MCP servers before it fails.
    #[arg(
        long,
        env = "SANDCRAB_AGENT_MCP_CONNECT_TIMEOUT_SECS",
        default_value_t = 20
    )]
    pub mcp_connect_timeout_secs: u64,

    /// Seconds one call of an MCP tool may take before the model is told it timed out.
    #[arg(
        long,
        env = "SANDCRAB_AGENT_MCP_CALL_TIMEOUT_SECS",
        default_value_t = 120
    )]
    pub mcp_call_timeout_secs: u64,

    /// Where session journals are written. Default: `<state root>/agent/sessions`.
    #[arg(long, env = "SANDCRAB_AGENT_SESSIONS_DIR")]
    pub sessions_dir: Option<PathBuf>,

    /// Directories a session may work in, separated by `:`. When set, `session/new` (and
    /// load, resume) is refused for a `cwd` or an additional directory that is not one of
    /// them or inside one. Unset: the client decides.
    #[arg(long, env = "SANDCRAB_AGENT_ALLOWED_ROOTS", value_delimiter = ':')]
    pub allowed_roots: Vec<PathBuf>,

    /// Run tools in this process, on this machine, instead of in a Sandcrab sandbox: for a
    /// host program that already isolates sandcrab-agent (a container or sandbox of its own).
    /// Isolation then comes entirely from that host. Never a default and never a fallback;
    /// refused together with --backend / SANDCRAB_BACKEND, --template, --network and --env.
    #[arg(long)]
    pub host_sandbox: bool,

    /// Run tools in a scripted stand-in instead of a sandbox (protocol tests only).
    #[arg(long, hide = true)]
    pub fake_executor: bool,

    /// Do not start the process that removes this one's Docker sandboxes if it is killed
    /// (tests of the sweep at the next start).
    #[arg(long, hide = true)]
    pub no_orphan_watch: bool,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "sandcrab-agent",
    version,
    about = "Minimal coding agent: Claude working inside a Sandcrab sandbox",
    long_about = "Minimal coding agent: Claude working inside a Sandcrab sandbox.\n\n\
        One ephemeral sandbox per session; persistent workspaces survive across sessions. \
        Without -p: interactive REPL (/exit, /reset, /compact, /ports, /cost, /login, \
        /logout, /model, /help). \
        With -p: run one task to completion (exit 0 = done, 1 = not done, 130 = Ctrl-C). \
        Every session is saved: --continue or --resume <id> picks one up again in a new \
        sandbox with the same mounts; `sandcrab-agent sessions` lists them.",
    after_help = "Zero config (the current directory, read-write; the platform's backend, \
        libkrun on Apple Silicon macOS, Docker elsewhere; with no key, /login saves one):\n  \
        sandcrab-agent\n\n\
        Example (landing page):\n  sandcrab-agent --workspace landing --template ts-dev \
        --mount-host docs/site:/kit:ro --network unrestricted --port 5173 \
        --backend docker\n\n\
        Hardware-isolated microVM (libkrun on Apple Silicon / Linux; `sandcrab libkrun install` \
        first):\n  sandcrab-agent --template base --mount-host .:/workspace:rw --network disabled \
        --backend libkrun\n\n\
        Work on host directories (mounted at /work/<name>; the first --rw is the working \
        directory):\n  sandcrab-agent --backend libkrun --rw ~/code/app --rw ~/code/lib \
        --ro ~/code/design-system\n\n\
        Pick up the last session of this directory (or of these mounts):\n  \
        sandcrab-agent --backend libkrun --continue\n\n\
        Model provider: --provider, else SANDCRAB_AGENT_PROVIDER, else the one of ANTHROPIC_API_KEY / \
        OPENCODE_API_KEY / OPENROUTER_API_KEY / SUBQ_API_KEY that is set (more than one: an error, name the \
        provider), else the saved default (/login, `sandcrab-agent config`). Base URL, key variable \
        and model each: the flag, else its SANDCRAB_AGENT_* variable, else (key, model) what /login \
        and /model saved, else the provider's default. Variables are read from the environment, then \
        a .env file (cwd up to the repo root). The names before 0.4.0 (CRABAGENT_*) still \
        work in 0.4.x.\n\n\
        One OpenCode Console key:\n  OPENCODE_API_KEY=... sandcrab-agent --provider opencode \
        --model <id> --backend docker\n\
        Any OpenAI-compatible server:\n  sandcrab-agent --provider openai-compatible --base-url \
        http://127.0.0.1:11434/v1 --model <id> --backend docker\n\
        The OpenAI API (Responses):\n  OPENAI_API_KEY=... sandcrab-agent --provider openai \
        --model <id> --backend docker"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// A host directory to work in, mounted read-write as the working directory, like a
    /// first `--rw`: `<dir>[:<guest_path>]`. With no mount, workspace or resume at all, the
    /// current directory is mounted this way (`sandcrab-agent` alone is `sandcrab-agent .`).
    #[arg(value_name = "DIR", value_parser = parse_dir_mount)]
    pub dir: Option<DirMount>,

    /// Persistent workspace mounted read-write at --cwd (default /workspace); created if
    /// missing.
    #[arg(long, short = 'w')]
    pub workspace: Option<String>,

    /// Sandbox template (default: ts-dev; with --resume / --continue, the session's).
    #[arg(long, short = 't')]
    pub template: Option<String>,

    /// Mount an existing workspace: `<workspace>:<guest_path>[:rw|ro]`. Repeatable.
    #[arg(long = "mount", short = 'm', value_parser = parse_mount)]
    pub mounts: Vec<WorkspaceMount>,

    /// Register a host directory as a workspace (reused if already registered) and mount
    /// it: `<host_dir>:<guest_path>[:ro|rw]` (default ro). Repeatable.
    #[arg(long = "mount-host", value_parser = parse_mount_host)]
    pub mount_hosts: Vec<HostMount>,

    /// Mount a host directory read-write: `<dir>[:<guest_path>]`, guest path
    /// `/work/<dir name>` by default. Repeatable. The first read-write mount is the working
    /// directory unless --cwd says otherwise.
    #[arg(long = "rw", value_name = "DIR[:GUEST_PATH]", value_parser = parse_dir_mount)]
    pub rw: Vec<DirMount>,

    /// Mount a host directory read-only: `<dir>[:<guest_path>]`, guest path
    /// `/work/<dir name>` by default. Repeatable.
    #[arg(long = "ro", value_name = "DIR[:GUEST_PATH]", value_parser = parse_dir_mount)]
    pub ro: Vec<DirMount>,

    /// Working directory in the sandbox (default: /workspace with --workspace, else the
    /// first rw mount, else the first mount, else the template workdir).
    #[arg(long)]
    pub cwd: Option<String>,

    /// Network policy: disabled | unrestricted (default: the template's).
    #[arg(long, value_parser = parse_network)]
    pub network: Option<NetworkPolicy>,

    /// Publish a guest port on host loopback. Repeatable.
    #[arg(long = "port")]
    pub ports: Vec<u16>,

    /// Sandbox environment variable `KEY=VALUE`. Repeatable.
    #[arg(long = "env", short = 'e', value_parser = parse_env)]
    pub env: Vec<(String, String)>,

    /// Runtime backend (explicit; no fallback): docker | libkrun (macOS Apple Silicon, Linux)
    /// | firecracker (Linux). Only backends compiled into this build parse.
    #[arg(long, env = "SANDCRAB_BACKEND", value_parser = parse_backend)]
    pub backend: Option<BackendArg>,

    /// Deprecated no-op (the docker backend needs no opt-in any more); prints a warning.
    /// Also SANDCRAB_ALLOW_INSECURE. Kept hidden for one release.
    #[arg(long, hide = true)]
    pub allow_insecure: bool,

    /// Sandcrab state root. Default: $SANDCRAB_HOME, else ~/.sandcrab.
    #[arg(long, env = "SANDCRAB_HOME", global = true)]
    pub state_dir: Option<PathBuf>,

    /// Template directory; repeatable, first wins. Default: ./templates, then
    /// <state root>/templates.
    #[arg(long = "templates-dir")]
    pub templates_dirs: Vec<PathBuf>,

    /// Host path of the static musl `crabd` (default: $SANDCRAB_CRABD, else
    /// <target dir>/<arch>-unknown-linux-musl/release/crabd, target dir $CARGO_TARGET_DIR or target/).
    #[arg(long)]
    pub crabd: Option<PathBuf>,

    /// Model provider: anthropic | openai-compatible (any Chat Completions or Responses
    /// server; needs --base-url and --model) | opencode | openrouter | subq (presets of
    /// openai-compatible) | openai (the OpenAI Responses API with OPENAI_API_KEY) | codex
    /// (see --allow-codex-token-reuse). Also SANDCRAB_AGENT_PROVIDER. Default: the one of
    /// anthropic, opencode, openrouter, subq whose key is set.
    #[arg(long, value_parser = parse_provider)]
    pub provider: Option<ProviderArg>,

    /// The API an openai-compatible server is spoken to in: chat (Chat Completions, the
    /// default) | responses. Also SANDCRAB_AGENT_WIRE_API.
    #[arg(long, value_name = "API", value_parser = parse_wire_api)]
    pub wire_api: Option<WireApi>,

    /// Allow `--provider codex`: reuse the ChatGPT sign-in that the Codex CLI stored
    /// (`codex login`, file store) on the ChatGPT-backed endpoint, refreshing it as Codex
    /// does. NOT ALLOWED by OpenAI's published terms as read on 2026-12-03: the route they
    /// offer to other clients is Sign in with ChatGPT with the client's own registration,
    /// its tokens obtained "only through OpenAI's supported sign-in flow", and their docs
    /// say "do not point it at ChatGPT's backend-api endpoints". The account holder risks
    /// rate limits, suspension or loss of the ChatGPT account. Not verified against the
    /// live service. Without this flag `--provider codex` is refused.
    #[arg(long)]
    pub allow_codex_token_reuse: bool,

    /// API base URL. Also SANDCRAB_AGENT_BASE_URL. Default: the provider's. For
    /// openai-compatible it ends with the version segment (`.../v1`). Needs a provider.
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// Name of the variable that holds the API key. Also SANDCRAB_AGENT_API_KEY_ENV. Default:
    /// ANTHROPIC_API_KEY, OPENCODE_API_KEY, OPENROUTER_API_KEY, SUBQ_API_KEY or OPENAI_API_KEY, by provider
    /// (codex reads no key).
    #[arg(long, value_name = "VAR")]
    pub api_key_env: Option<String>,

    /// Model id. Default: claude-sonnet-5-5 for anthropic; required for every other
    /// provider.
    #[arg(long, env = "SANDCRAB_AGENT_MODEL")]
    pub model: Option<String>,

    /// OpenAI paths: send the model's reasoning back with its earlier messages (some
    /// servers need it, some reject it). `--echo-reasoning` or `--echo-reasoning=false`.
    /// Also SANDCRAB_AGENT_ECHO_REASONING. Default: on for openrouter and on the Responses API
    /// (encrypted reasoning items).
    #[arg(long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub echo_reasoning: Option<bool>,

    /// OpenAI-compatible providers: send `cache_control` breakpoints. `--cache-control` or
    /// `--cache-control=false`. Also SANDCRAB_AGENT_CACHE_CONTROL. Default: on for openrouter
    /// with an `anthropic/` model.
    #[arg(long, value_name = "BOOL", num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    pub cache_control: Option<bool>,

    /// Effort (anthropic: output_config.effort; Responses: reasoning.effort; Chat
    /// Completions: reasoning_effort). Default: the model's default.
    #[arg(long, env = "SANDCRAB_AGENT_EFFORT", value_parser = ["low", "medium", "high", "xhigh", "max"])]
    pub effort: Option<String>,

    /// max_tokens per model response. Default: 64000 for anthropic; the server's own limit
    /// on the OpenAI paths (not sent unless given; never sent for codex).
    #[arg(long)]
    pub max_tokens: Option<u32>,

    /// Model calls per user turn before giving up.
    #[arg(long, env = "SANDCRAB_AGENT_MAX_TURNS", default_value_t = 100)]
    pub max_turns: u32,

    /// Retries of model requests per user turn, summed over its requests (0: no cap).
    #[arg(long, env = "SANDCRAB_AGENT_MAX_RETRIES", default_value_t = 20)]
    pub max_retries: u32,

    /// Seconds one user turn may run, checked before each model request. Default: no cap.
    #[arg(long, env = "SANDCRAB_AGENT_MAX_WALL_SECS")]
    pub max_wall_secs: Option<u64>,

    /// Tokens one user turn may use (prompt tokens of every request plus output).
    /// Default: no cap.
    #[arg(long, env = "SANDCRAB_AGENT_MAX_TURN_TOKENS")]
    pub max_turn_tokens: Option<u64>,

    /// US dollars one user turn may cost, where the cost is known. Default: no cap.
    #[arg(long, env = "SANDCRAB_AGENT_MAX_TURN_COST")]
    pub max_turn_cost: Option<f64>,

    /// Stop a turn when the same tool calls returned the same results this many rounds in
    /// a row (0: never).
    #[arg(long, env = "SANDCRAB_AGENT_LOOP_LIMIT", default_value_t = 8)]
    pub loop_limit: u32,

    /// The model's context window in tokens. Default: known per model family, else 128000.
    #[arg(long, env = "SANDCRAB_AGENT_CONTEXT_WINDOW")]
    pub context_window: Option<u64>,

    /// Comma-separated features provided by the embedding host.
    #[arg(
        long,
        global = true,
        env = "SANDCRAB_AGENT_HOST_OWNED",
        value_delimiter = ','
    )]
    pub host_owned: Option<Vec<String>>,
    #[arg(skip)]
    pub compact_at_explicit: bool,

    /// Compact the conversation when it takes this percentage of the context window
    /// (after the reserve for the answer). 0: never automatically.
    #[arg(long, env = "SANDCRAB_AGENT_COMPACT_AT", default_value_t = crate::engine::context::DEFAULT_COMPACT_AT_PCT)]
    pub compact_at: u8,

    /// Tokens of the context window kept free for the model's answer.
    #[arg(long, env = "SANDCRAB_AGENT_CONTEXT_RESERVE", default_value_t = 20_000)]
    pub context_reserve: u64,

    /// The most bytes one tool result may put into the conversation.
    #[arg(
        long,
        env = "SANDCRAB_AGENT_MAX_RESULT_BYTES",
        default_value_t = 98_304
    )]
    pub max_result_bytes: usize,

    /// Do not send the server-side refusal fallback (`fallbacks: "default"`).
    #[arg(long)]
    pub no_fallback: bool,

    /// Resume the stored session ID in a new sandbox with the mounts it was started with
    /// (`sandcrab-agent sessions` lists ids).
    #[arg(long, value_name = "ID", conflicts_with = "continue_last")]
    pub resume: Option<String>,

    /// Resume the most recent session: the one with the mounts given on this command
    /// line, or, when none are given, the one started from the current directory.
    #[arg(long = "continue")]
    pub continue_last: bool,

    /// With --resume / --continue: use the mounts of this command line although they
    /// differ from the session's (without it, that is an error).
    #[arg(long)]
    pub override_mounts: bool,

    /// Run one task and exit (`-` reads it from stdin). Without it: interactive REPL.
    #[arg(long, short = 'p')]
    pub prompt: Option<String>,

    /// With -p: keep the sandbox (and its published ports) up for SECS after the task
    /// finishes, so a preview URL stays reachable; Ctrl-C ends the hold early. Default 0:
    /// the sandbox is destroyed right away.
    #[arg(long, value_name = "SECS", default_value_t = 0, requires = "prompt")]
    pub keep_alive: u64,

    /// .env file to read the API key (etc.) from. Default: the first .env from the
    /// current directory up to the repository root.
    #[arg(long)]
    pub env_file: Option<PathBuf>,

    /// Print timing marks: start-up, sandbox spawn, and per turn the time to first token,
    /// each tool round trip and the harness overhead of every step.
    #[arg(long)]
    pub timings: bool,

    /// Print the fixed prefix of an `acp --host-sandbox` session in the current directory
    /// (the system prompt and the tool definitions every model request starts with), part
    /// by part with its size, then exit. Starts no sandbox and calls no model. Takes no task,
    /// session or subcommand, and none of the flags that would shape a session's prefix
    /// (directories, mounts, workspace, template, network): the report is for the current
    /// directory only.
    #[arg(long, conflicts_with_all = [
        "prompt", "resume", "continue_last", "dir", "workspace", "template", "mounts",
        "mount_hosts", "rw", "ro", "cwd", "network",
    ])]
    pub context_report: bool,

    /// Debug logs to stderr (-vv for more).
    #[arg(long, short = 'v', action = clap::ArgAction::Count)]
    pub verbose: u8,
}

impl Cli {
    /// The context and per-prompt limits the flags (or their environment variables) give.
    #[must_use]
    pub fn limits(&self) -> crate::engine::Limits {
        use crate::engine::{Budget, ContextConfig, Limits};
        Limits {
            context: ContextConfig {
                window: self.context_window.filter(|w| *w > 0),
                reserve_output: self.context_reserve,
                compact_at_pct: self.compact_at.min(100),
                max_result_bytes: self.max_result_bytes,
                ..ContextConfig::default()
            },
            budget: Budget {
                max_retries: self.max_retries,
                max_wall: self.max_wall_secs.map(std::time::Duration::from_secs),
                max_tokens: self.max_turn_tokens,
                max_cost_usd: self.max_turn_cost.filter(|c| *c > 0.0),
                loop_limit: self.loop_limit,
            },
        }
    }

    /// Every host directory to mount: `--mount-host`, then `DIR`, then `--rw`, then `--ro`.
    /// With no mount of any kind, no workspace and no resume: the current directory,
    /// read-write. Fails on a missing directory and on two host mounts with one guest path.
    pub fn host_mounts(&self) -> Result<Vec<HostMount>, String> {
        let zero_config = self.dir.is_none()
            && self.workspace.is_none()
            && self.mounts.is_empty()
            && self.mount_hosts.is_empty()
            && self.rw.is_empty()
            && self.ro.is_empty()
            && self.resume.is_none()
            && !self.continue_last;
        let here = zero_config.then(|| DirMount {
            host: PathBuf::from("."),
            guest: None,
        });
        let rw: Vec<DirMount> = self
            .dir
            .iter()
            .chain(here.iter())
            .chain(self.rw.iter())
            .cloned()
            .collect();
        resolve_dir_mounts(&self.mount_hosts, &rw, &self.ro)
    }

    /// What the flags say about the provider. The variables are read by
    /// [`provider::resolve`]; saved settings are not part of it (the command line adds
    /// them, `sandcrab-agent acp` does not).
    #[must_use]
    pub fn provider_request(&self) -> ProviderRequest<'_> {
        ProviderRequest {
            provider: self.provider,
            base_url: self.base_url.as_deref(),
            model: self.model.as_deref(),
            api_key_env: self.api_key_env.as_deref(),
            wire_api: self.wire_api,
            allow_codex_token_reuse: self.allow_codex_token_reuse,
            saved: None,
        }
    }

    /// The request options of the model client: each flag, else its variable (read with
    /// `lookup`), else the provider's default.
    #[must_use]
    pub fn client_options(&self, lookup: &dyn Fn(&str) -> Option<String>) -> ClientOptions {
        let on = |flag: Option<bool>, var: &str| flag.or_else(|| lookup(var).map(|v| truthy(&v)));
        ClientOptions {
            max_tokens: self.max_tokens,
            effort: self.effort.clone(),
            fallback: !self.no_fallback,
            echo_reasoning: on(self.echo_reasoning, provider::ECHO_REASONING_ENV),
            cache_control: on(self.cache_control, provider::CACHE_CONTROL_ENV),
            reasoning_summary: on(None, provider::REASONING_SUMMARY_ENV),
        }
    }
}

impl Cli {
    /// Parse the process's command line, `name` being the program's name for `--version`
    /// and `--help` ([`crate::names::program_name`]). An agent variable read by a flag that
    /// is not set by its name (`SANDCRAB_AGENT_*`) is read by its old one (`SANDCRAB_AGENT_*`),
    /// with the same parsing and the same errors ([`with_old_env`]). Exits on a usage error,
    /// as `Parser::parse` does.
    #[must_use]
    pub fn parse_as(name: &'static str) -> Self {
        use clap::CommandFactory as _;
        let set = |k: &str| crate::names::is_set(std::env::var(k).ok().as_deref());
        let cmd = with_old_env(Self::command().name(name), &set);
        Self::parse_matches(cmd.get_matches()).unwrap_or_else(|e| e.exit())
    }

    pub fn parse_matches(mut matches: clap::ArgMatches) -> Result<Self, clap::Error> {
        use clap::FromArgMatches as _;
        let explicit =
            matches.value_source("compact_at") != Some(clap::parser::ValueSource::DefaultValue);
        let mut cli = Self::from_arg_matches_mut(&mut matches)?;
        cli.compact_at_explicit = explicit && cli.compact_at > 0;
        Ok(cli)
    }

    pub fn startup_owned(
        &self,
        acp: Option<&AcpArgs>,
    ) -> anyhow::Result<crate::host_mode::HostOwned> {
        let names = self.host_owned.as_deref().unwrap_or_default();
        let mut owned = crate::host_mode::HostOwned::parse_startup_names(names)?;
        if acp.is_some_and(|a| a.host_sandbox) {
            anyhow::ensure!(
                !names.iter().any(|n| n.trim() == "none"),
                "--host-sandbox conflicts with --host-owned none"
            );
            owned = owned.union(crate::host_mode::HostOwned::HOST_SANDBOX);
        }
        anyhow::ensure!(
            !(owned.sessions
                && (self.resume.is_some()
                    || self.continue_last
                    || acp.is_some_and(|a| a.sessions_dir.is_some()))),
            "host-owned sessions conflicts with --sessions-dir, --resume or --continue"
        );
        anyhow::ensure!(
            !(owned.compaction && self.compact_at_explicit),
            "host-owned compaction conflicts with explicit --compact-at"
        );
        Ok(owned)
    }
}

/// `cmd` (and its subcommands) with every argument read from a `SANDCRAB_AGENT_*` variable
/// that `set` says is unset, while its `SANDCRAB_AGENT_*` spelling is set, read from the old
/// spelling instead. `set`: whether a variable of the process environment is set.
#[must_use]
pub fn with_old_env(mut cmd: clap::Command, set: &dyn Fn(&str) -> bool) -> clap::Command {
    let swaps: Vec<(clap::Id, String)> = cmd
        .get_arguments()
        .filter_map(|a| {
            let new = a.get_env()?.to_str()?;
            let old = crate::names::old_spelling(new)?;
            (!set(new) && set(&old)).then(|| (a.get_id().clone(), old))
        })
        .collect();
    for (id, old) in swaps {
        cmd = cmd.mut_arg(id, |a| a.env(old));
    }
    let subs: Vec<String> = cmd
        .get_subcommands()
        .map(|c| c.get_name().to_owned())
        .collect();
    for sub in subs {
        cmd = cmd.mut_subcommand(sub, |c| with_old_env(c, set));
    }
    cmd
}

/// What `sandcrab-agent acp --host-sandbox` prints to stderr at every start.
pub const HOST_SANDBOX_NOTICE: &str =
    "sandcrab-agent: host-sandbox mode (tools run in this process; caller owns isolation)";

/// `--host-sandbox` with anything that asks for a sandbox, or for what only a sandbox can
/// do, is refused rather than half honoured: the mode never mixes with a backend
/// (invariant 1), and a network policy, template or sandbox variables it cannot apply are
/// not dropped in silence.
pub fn check_host_sandbox(cli: &Cli, args: &AcpArgs) -> Result<(), String> {
    if !args.host_sandbox {
        return Ok(());
    }
    let with = |what: &str, why: &str| {
        Err(format!(
            "--host-sandbox cannot be combined with {what}: {why}"
        ))
    };
    if args.fake_executor {
        return with(
            "--fake-executor",
            "one says where tools run, the other runs none",
        );
    }
    if let Some(b) = cli.backend {
        return with(
            &format!("--backend {} (or SANDCRAB_BACKEND)", b.name()),
            "host-sandbox mode runs tools in this process, a backend runs them in a sandbox; \
             choose one",
        );
    }
    if cli.template.is_some() {
        return with("--template", "there is no sandbox to start from a template");
    }
    if cli.network.is_some() {
        return with(
            "--network",
            "this process cannot apply a network policy to its tools; the caller's isolation \
             decides what they reach",
        );
    }
    if !cli.env.is_empty() {
        return with(
            "--env",
            "there is no sandbox environment; tools inherit this process's",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sandcrab_sdk::WorkspaceRef;

    use super::*;

    #[test]
    fn compact_at_default_and_overrides_apply_to_cli_and_acp() {
        const EXPECTED: &str = "SANDCRAB_TEST_COMPACT_AT_EXPECTED";
        const SETTING: &str = "SANDCRAB_AGENT_COMPACT_AT";
        if let Ok(expected) = std::env::var(EXPECTED) {
            let expected: u8 = expected.parse().unwrap();
            for acp in [false, true] {
                let args = |flags: &[&'static str]| {
                    let mut argv = vec!["sandcrab-agent"];
                    argv.extend_from_slice(flags);
                    if acp {
                        argv.push("acp");
                    }
                    Cli::try_parse_from(argv)
                        .unwrap()
                        .limits()
                        .context
                        .compact_at_pct
                };
                assert_eq!(args(&[]), expected);
                assert_eq!(args(&["--compact-at", "70"]), 70);
                assert_eq!(args(&["--compact-at", "0"]), 0);
            }
            return;
        }
        for (setting, expected) in [(None, "40"), (Some("65"), "65")] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "cli::tests::compact_at_default_and_overrides_apply_to_cli_and_acp",
                ])
                .env(EXPECTED, expected);
            match setting {
                Some(value) => child.env(SETTING, value),
                None => child.env_remove(SETTING),
            };
            let output = child.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            // A filter that matches nothing also exits 0: the child must have run this test.
            assert!(
                output.status.success() && stdout.contains(" 1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn acp_of(argv: &[&str]) -> Result<(Cli, AcpArgs), clap::Error> {
        let mut cli = Cli::try_parse_from(argv)?;
        // Not from the environment the tests run in.
        if !argv.contains(&"--backend") {
            cli.backend = None;
        }
        let Some(Command::Acp(args)) = cli.command.clone() else {
            panic!("not acp: {argv:?}");
        };
        Ok((cli, args))
    }

    /// The env names of `cmd`'s arguments (its subcommands' too), by argument id.
    fn env_names(cmd: &clap::Command) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = cmd
            .get_arguments()
            .filter_map(|a| {
                let env = a.get_env()?.to_str()?.to_owned();
                Some((format!("{} {}", cmd.get_name(), a.get_id()), env))
            })
            .collect();
        for sub in cmd.get_subcommands() {
            out.extend(env_names(sub));
        }
        out
    }

    #[test]
    fn every_agent_flag_variable_is_spelled_sandcrab_agent() {
        use clap::CommandFactory as _;
        let names = env_names(&Cli::command());
        assert!(!names.is_empty());
        for (arg, env) in &names {
            assert!(
                !env.starts_with(crate::names::OLD_ENV_PREFIX),
                "{arg} still reads {env}"
            );
        }
        // The flags polvo-bot's plugin sets through the environment, among others.
        for env in [
            "SANDCRAB_AGENT_MODEL",
            "SANDCRAB_AGENT_ACP_MODE",
            "SANDCRAB_AGENT_PERMISSION_TIMEOUT_SECS",
            "SANDCRAB_AGENT_MCP_CALL_TIMEOUT_SECS",
            "SANDCRAB_AGENT_SESSIONS_DIR",
            "SANDCRAB_AGENT_ALLOWED_ROOTS",
            "SANDCRAB_AGENT_CONTEXT_WINDOW",
        ] {
            assert!(names.iter().any(|(_, e)| e == env), "no flag reads {env}");
        }
    }

    #[test]
    fn a_flag_variable_set_only_by_its_old_name_is_read_by_it() {
        use clap::CommandFactory as _;
        let set = |k: &str| {
            matches!(
                k,
                "CRABAGENT_MODEL"
                    | "CRABAGENT_ACP_MODE"
                    | "CRABAGENT_ALLOWED_ROOTS"
                    | "SANDCRAB_AGENT_ALLOWED_ROOTS"
                    | "CRABAGENT_HOME"
            )
        };
        let cmd = with_old_env(Cli::command(), &set);
        let names = env_names(&cmd);
        let env_of = |arg: &str| {
            names
                .iter()
                .find(|(a, _)| a == arg)
                .map(|(_, e)| e.as_str())
                .unwrap()
        };
        // Old name only: read by it.
        assert_eq!(env_of("sandcrab-agent model"), "CRABAGENT_MODEL");
        // In a subcommand too.
        assert_eq!(env_of("acp mode"), "CRABAGENT_ACP_MODE");
        // Both set: the new name.
        assert_eq!(env_of("acp allowed_roots"), "SANDCRAB_AGENT_ALLOWED_ROOTS");
        // Neither set: the new name.
        assert_eq!(env_of("acp sessions_dir"), "SANDCRAB_AGENT_SESSIONS_DIR");
        assert_eq!(
            env_of("sandcrab-agent max_turns"),
            "SANDCRAB_AGENT_MAX_TURNS"
        );
        // Not an agent variable: untouched.
        assert_eq!(env_of("sandcrab-agent state_dir"), "SANDCRAB_HOME");
    }

    #[test]
    fn startup_host_feature_conflicts() {
        use clap::CommandFactory as _;
        for (args, accepted) in [
            ("--host-owned isolation", false),
            ("--host-owned none acp --host-sandbox", false),
            ("--host-owned browser acp --host-sandbox", true),
            ("--host-owned sessions --resume abc", false),
            ("--host-owned sessions --continue", false),
            ("--host-owned sessions acp --sessions-dir sessions", false),
            ("--host-owned compaction", true),
            ("--host-owned compaction --compact-at 0", true),
            ("--host-owned compaction --compact-at 40", false),
        ] {
            let args_iter = std::iter::once("sandcrab-agent").chain(args.split_whitespace());
            let cli = Cli::parse_matches(Cli::command().try_get_matches_from(args_iter).unwrap())
                .unwrap();
            let acp = match &cli.command {
                Some(Command::Acp(args)) => Some(args),
                _ => None,
            };
            assert_eq!(cli.startup_owned(acp).is_ok(), accepted, "{args}");
        }
    }

    #[test]
    fn context_report_takes_no_task_or_session() {
        assert!(Cli::try_parse_from(["sandcrab-agent", "--context-report"]).is_ok());
        for extra in [
            &["-p", "fix the build"][..],
            &["--resume", "abc"],
            &["--continue"],
            &["../lib"],
            &["--rw", "../lib"],
            &["--ro", "../lib"],
            &["--cwd", "/work/lib"],
            &["--workspace", "w"],
            &["--template", "base"],
            &["--mount", "w:/w"],
            &["--mount-host", "../lib:/lib"],
            &["--network", "disabled"],
        ] {
            let argv = [&["sandcrab-agent", "--context-report"][..], extra].concat();
            let e = Cli::try_parse_from(argv).unwrap_err();
            assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{e}");
        }
    }

    #[test]
    fn host_sandbox_is_a_flag_of_acp_only() {
        let e = Cli::try_parse_from(["sandcrab-agent", "--host-sandbox"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "{e}");
        let e = Cli::try_parse_from(["sandcrab-agent", "--host-sandbox", "acp"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::UnknownArgument, "{e}");
        let (cli, args) = acp_of(&["sandcrab-agent", "acp", "--host-sandbox"]).unwrap();
        assert!(args.host_sandbox);
        assert_eq!(check_host_sandbox(&cli, &args), Ok(()));
        // Off unless given: never a default.
        let (cli, args) = acp_of(&["sandcrab-agent", "acp"]).unwrap();
        assert!(!args.host_sandbox);
        assert_eq!(check_host_sandbox(&cli, &args), Ok(()));
    }

    #[test]
    fn host_sandbox_refuses_what_it_cannot_honour() {
        let refused = |argv: &[&str], needle: &str| {
            let (cli, args) = acp_of(argv).unwrap();
            let e = check_host_sandbox(&cli, &args).unwrap_err();
            assert!(
                e.starts_with("--host-sandbox cannot be combined with") && e.contains(needle),
                "{argv:?}: {e}"
            );
        };
        refused(
            &["sandcrab-agent", "acp", "--host-sandbox", "--fake-executor"],
            "--fake-executor",
        );
        refused(
            &[
                "sandcrab-agent",
                "--template",
                "base",
                "acp",
                "--host-sandbox",
            ],
            "--template",
        );
        refused(
            &[
                "sandcrab-agent",
                "--network",
                "disabled",
                "acp",
                "--host-sandbox",
            ],
            "--network",
        );
        refused(
            &["sandcrab-agent", "--env", "A=b", "acp", "--host-sandbox"],
            "--env",
        );
        #[cfg(feature = "docker")]
        refused(
            &[
                "sandcrab-agent",
                "--backend",
                "docker",
                "acp",
                "--host-sandbox",
            ],
            "SANDCRAB_BACKEND",
        );
        // The same backend without the flag is the ordinary ACP mode.
        #[cfg(feature = "docker")]
        {
            let (cli, args) = acp_of(&["sandcrab-agent", "--backend", "docker", "acp"]).unwrap();
            assert_eq!(check_host_sandbox(&cli, &args), Ok(()));
        }
    }

    #[test]
    fn mount_host_specs() {
        let m = parse_mount_host("docs/site:/kit:ro").unwrap();
        assert_eq!(m.host, PathBuf::from("docs/site"));
        assert_eq!(m.guest, PathBuf::from("/kit"));
        assert_eq!(m.mode, MountMode::ReadOnly);
        assert_eq!(parse_mount_host("a:/b").unwrap().mode, MountMode::ReadOnly);
        assert_eq!(
            parse_mount_host("a:/b:rw").unwrap().mode,
            MountMode::ReadWrite
        );
        for bad in ["a", "a:b", ":/b", "a:/b:rx", "a:/b:ro:x"] {
            assert!(parse_mount_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rw_ro_specs() {
        let d = parse_dir_mount("~/code/app").unwrap();
        assert_eq!(d.host, PathBuf::from("~/code/app"));
        assert_eq!(d.guest, None);
        let d = parse_dir_mount("../lib:/src/lib").unwrap();
        assert_eq!(d.host, PathBuf::from("../lib"));
        assert_eq!(d.guest, Some(PathBuf::from("/src/lib")));
        let e = parse_dir_mount("a:/b:rw").unwrap_err();
        assert!(e.contains("the mode comes from the flag"), "{e}");
        let e = parse_dir_mount("a:b").unwrap_err();
        assert!(e.contains("must be absolute"), "{e}");
        assert!(parse_dir_mount(":/b").is_err());
        assert!(parse_dir_mount("").is_err());

        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--rw",
            "a",
            "--ro",
            "b:/kit",
            "--rw",
            "c",
            "--timings",
        ])
        .unwrap();
        assert_eq!(c.rw.len(), 2);
        assert_eq!(c.rw[1].host, PathBuf::from("c"));
        assert_eq!(c.ro[0].guest, Some(PathBuf::from("/kit")));
        assert!(c.timings);
        assert!(Cli::try_parse_from(["sandcrab-agent", "--rw", "a:rel"]).is_err());
    }

    #[test]
    fn rw_ro_resolve_to_host_mounts() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let lib = dir.path().join("lib");
        let other_app = dir.path().join("other/app");
        for d in [&app, &lib, &other_app] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(dir.path().join("file"), "x").unwrap();
        let dm = |host: &Path, guest: Option<&str>| DirMount {
            host: host.to_owned(),
            guest: guest.map(PathBuf::from),
        };

        // Defaults: /work/<name>; --rw before --ro; modes from the flags.
        let m = resolve_dir_mounts(&[], &[dm(&app, None)], &[dm(&lib, Some("/kit"))]).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].host, app);
        assert_eq!(m[0].guest, PathBuf::from("/work/app"));
        assert_eq!(m[0].mode, MountMode::ReadWrite);
        assert_eq!(m[1].guest, PathBuf::from("/kit"));
        assert_eq!(m[1].mode, MountMode::ReadOnly);

        // `--mount-host` mounts come first and are kept as they are.
        let explicit = parse_mount_host("docs:/docs").unwrap();
        let m =
            resolve_dir_mounts(std::slice::from_ref(&explicit), &[dm(&app, None)], &[]).unwrap();
        assert_eq!(m[0], explicit);
        assert_eq!(m[1].guest, PathBuf::from("/work/app"));

        // The name is the directory's own, also through `.`.
        let m = resolve_dir_mounts(&[], &[dm(&app.join("."), None)], &[]).unwrap();
        assert_eq!(m[0].guest, PathBuf::from("/work/app"));

        // Missing directory, a file, a duplicate guest path: clear errors.
        let gone = dir.path().join("gone");
        let e = resolve_dir_mounts(&[], &[dm(&gone, None)], &[]).unwrap_err();
        assert_eq!(e, format!("--rw {}: no such directory", gone.display()));
        let file = dir.path().join("file");
        let e = resolve_dir_mounts(&[], &[], &[dm(&file, None)]).unwrap_err();
        assert_eq!(e, format!("--ro {}: not a directory", file.display()));
        let e = resolve_dir_mounts(&[], &[dm(&app, None)], &[dm(&other_app, None)]).unwrap_err();
        assert!(
            e.starts_with(&format!("--ro {}", other_app.display())),
            "{e}"
        );
        assert!(
            e.contains("guest path `/work/app` is already used by --rw")
                && e.contains(":/work/app-2"),
            "{e}"
        );
        let e = resolve_dir_mounts(
            &[parse_mount_host("docs:/kit").unwrap()],
            &[dm(&app, Some("/kit"))],
            &[],
        )
        .unwrap_err();
        assert!(e.contains("already used by --mount-host docs"), "{e}");
        // An explicit guest path settles it.
        resolve_dir_mounts(
            &[],
            &[dm(&app, None)],
            &[dm(&other_app, Some("/work/app-2"))],
        )
        .unwrap();
    }

    #[test]
    fn no_arguments_or_a_dot_mount_the_current_directory_read_write() {
        // `cargo test` runs in the crate's directory.
        let name = std::env::current_dir()
            .unwrap()
            .file_name()
            .unwrap()
            .to_owned();
        let only_cwd = vec![HostMount {
            host: PathBuf::from("."),
            guest: Path::new(DEFAULT_DIR_MOUNT_ROOT).join(&name),
            mode: MountMode::ReadWrite,
        }];
        for args in [
            &["sandcrab-agent"][..],
            &["sandcrab-agent", "."],
            &["sandcrab-agent", "-p", "go"],
        ] {
            let c = Cli::try_parse_from(args).unwrap();
            assert_eq!(c.host_mounts().unwrap(), only_cwd, "{args:?}");
            assert!(c.mounts.is_empty() && c.workspace.is_none(), "{args:?}");
        }
        // `.` next to other mounts: the current directory comes first.
        let c = Cli::try_parse_from(["sandcrab-agent", ".", "--ro", "src:/kit"]).unwrap();
        let m = c.host_mounts().unwrap();
        assert_eq!(m[0], only_cwd[0]);
        assert_eq!((m.len(), m[1].mode), (2, MountMode::ReadOnly));
        // Any mount, a workspace or a resume: nothing is added.
        for args in [
            &["sandcrab-agent", "--ro", "src"][..],
            &["sandcrab-agent", "-w", "site"],
            &["sandcrab-agent", "-m", "lib:/lib"],
            &["sandcrab-agent", "--mount-host", "src:/src"],
            &["sandcrab-agent", "--continue"],
            &["sandcrab-agent", "--resume", "x"],
        ] {
            let c = Cli::try_parse_from(args).unwrap();
            assert!(
                !c.host_mounts()
                    .unwrap()
                    .iter()
                    .any(|m| m.host == Path::new(".")),
                "{args:?}"
            );
        }
        // The subcommands are still subcommands.
        let c = Cli::try_parse_from(["sandcrab-agent", "sessions"]).unwrap();
        assert_eq!(
            (c.command, c.dir),
            (Some(Command::Sessions(SessionsArgs { action: None })), None)
        );
        assert!(Cli::try_parse_from(["sandcrab-agent", ".", "..", "x"]).is_err());
    }

    #[test]
    fn the_backend_is_the_flag_then_the_saved_one_then_the_platform_default() {
        let platform = platform_default_backend();
        if cfg!(feature = "docker") || LIBKRUN_COMPILED {
            let p = platform.unwrap();
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) && LIBKRUN_COMPILED {
                assert_eq!(p.name(), "libkrun");
            } else if cfg!(feature = "docker") {
                assert_eq!(p.name(), "docker");
            }
            let (b, src) = choose_backend(None, None).unwrap();
            assert_eq!((b, src), (p, BackendSource::PlatformDefault));
            assert!(src.describe().contains("default on this platform"));
        }
        #[cfg(feature = "docker")]
        {
            let (b, src) = choose_backend(None, Some("docker")).unwrap();
            assert_eq!((b, src), (BackendArg::Docker, BackendSource::Saved));
            assert!(src.describe().contains("saved default"));
            let (b, src) = choose_backend(Some(BackendArg::Docker), Some("qemu")).unwrap();
            assert_eq!((b, src), (BackendArg::Docker, BackendSource::Flag));
        }
        #[cfg(all(feature = "docker", feature = "libkrun", target_os = "linux"))]
        {
            let (b, _) = choose_backend(Some(BackendArg::Docker), Some("libkrun")).unwrap();
            assert_eq!(b, BackendArg::Docker);
            let (b, _) = choose_backend(None, Some("libkrun")).unwrap();
            assert_eq!(b, BackendArg::Libkrun);
        }
        let e = choose_backend(None, Some("qemu")).unwrap_err();
        assert!(
            e.contains("saved default backend") && e.contains("unknown backend"),
            "{e}"
        );
    }

    #[test]
    fn the_working_directory_is_the_first_rw_mount_else_the_first_mount() {
        let m = |guest: &str, mode| WorkspaceMount {
            workspace: WorkspaceRef::parse("w"),
            guest_path: PathBuf::from(guest),
            mode,
            sync: None,
        };
        let (ro, rw) = (MountMode::ReadOnly, MountMode::ReadWrite);
        assert_eq!(
            default_cwd(&[m("/kit", ro), m("/work/app", rw)]).as_deref(),
            Some("/work/app")
        );
        // Only read-only mounts: the first of them, not the template's directory.
        assert_eq!(
            default_cwd(&[m("/work/docs", ro), m("/kit", ro)]).as_deref(),
            Some("/work/docs")
        );
        assert_eq!(default_cwd(&[]), None);
    }

    #[test]
    fn config_subcommand_parses() {
        let c = Cli::try_parse_from(["sandcrab-agent", "config"]).unwrap();
        assert_eq!(
            c.command,
            Some(Command::Config(ConfigArgs { action: None }))
        );
        let c =
            Cli::try_parse_from(["sandcrab-agent", "config", "set", "backend", "docker"]).unwrap();
        assert_eq!(
            c.command,
            Some(Command::Config(ConfigArgs {
                action: Some(ConfigAction::Set {
                    key: ConfigKey::Backend,
                    value: "docker".into()
                })
            }))
        );
        let c = Cli::try_parse_from(["sandcrab-agent", "config", "unset", "provider"]).unwrap();
        assert_eq!(
            c.command,
            Some(Command::Config(ConfigArgs {
                action: Some(ConfigAction::Unset {
                    key: ConfigKey::Provider
                })
            }))
        );
        assert!(Cli::try_parse_from(["sandcrab-agent", "config", "set", "colour", "x"]).is_err());
    }

    #[test]
    fn backends_parse_only_when_compiled() {
        #[cfg(feature = "docker")]
        assert_eq!(parse_backend("docker").unwrap(), BackendArg::Docker);
        if FIRECRACKER_COMPILED {
            #[cfg(all(feature = "firecracker", target_os = "linux"))]
            {
                assert_eq!(
                    parse_backend("firecracker").unwrap(),
                    BackendArg::Firecracker
                );
                assert_eq!(parse_backend("fc").unwrap(), BackendArg::Firecracker);
            }
            assert!(compiled_backends().contains("firecracker"));
        } else {
            let e = parse_backend("firecracker").unwrap_err();
            assert!(e.contains("not compiled into this build"), "{e}");
            assert!(!compiled_backends().contains("firecracker"));
        }
        if LIBKRUN_COMPILED {
            #[cfg(all(
                feature = "libkrun",
                any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
            ))]
            {
                assert_eq!(parse_backend("libkrun").unwrap(), BackendArg::Libkrun);
                assert_eq!(parse_backend("krun").unwrap(), BackendArg::Libkrun);
            }
            assert!(compiled_backends().contains("libkrun"));
        } else {
            let e = parse_backend("libkrun").unwrap_err();
            assert!(e.contains("macOS aarch64 and Linux only"), "{e}");
            assert!(!compiled_backends().contains("libkrun"));
        }
        let e = parse_backend("cloud-hypervisor").unwrap_err();
        assert!(e.contains("not available"), "{e}");
        assert!(
            parse_backend("qemu")
                .unwrap_err()
                .contains("unknown backend")
        );
    }

    #[test]
    fn keep_alive_needs_one_shot() {
        let c = Cli::try_parse_from(["sandcrab-agent", "-p", "go", "--keep-alive", "300"]).unwrap();
        assert_eq!(c.keep_alive, 300);
        assert_eq!(
            Cli::try_parse_from(["sandcrab-agent", "-p", "go"])
                .unwrap()
                .keep_alive,
            0
        );
        assert!(Cli::try_parse_from(["sandcrab-agent", "--keep-alive", "5"]).is_err());
    }

    #[test]
    fn provider_flags_parse() {
        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--provider",
            "openai-compatible",
            "--base-url",
            "http://127.0.0.1:11434/v1",
            "--api-key-env",
            "MY_KEY",
            "--model",
            "qwen",
            "--max-tokens",
            "4096",
            "--echo-reasoning",
        ])
        .unwrap();
        assert_eq!(c.provider, Some(ProviderArg::OpenAiCompatible));
        assert_eq!(c.base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));
        assert_eq!(c.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(c.max_tokens, Some(4096));
        assert_eq!((c.echo_reasoning, c.cache_control), (Some(true), None));
        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--cache-control=false",
            "--echo-reasoning=false",
            "-p",
            "go",
        ])
        .unwrap();
        assert_eq!(
            (c.echo_reasoning, c.cache_control),
            (Some(false), Some(false))
        );
        assert_eq!(c.prompt.as_deref(), Some("go"));
        for p in ["anthropic", "opencode", "openrouter", "openai", "codex"] {
            assert!(Cli::try_parse_from(["sandcrab-agent", "--provider", p]).is_ok());
        }
        assert!(Cli::try_parse_from(["sandcrab-agent", "--provider", "bedrock"]).is_err());

        assert_eq!((c.wire_api, c.allow_codex_token_reuse), (None, false));
        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--provider",
            "openai-compatible",
            "--wire-api",
            "responses",
        ])
        .unwrap();
        assert_eq!(c.wire_api, Some(WireApi::OpenAiResponses));
        assert!(Cli::try_parse_from(["sandcrab-agent", "--wire-api", "grpc"]).is_err());
        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--provider",
            "codex",
            "--allow-codex-token-reuse",
        ])
        .unwrap();
        assert_eq!(c.provider, Some(ProviderArg::Codex));
        assert!(c.allow_codex_token_reuse);
        // The flag's help states the finding, so nobody opts in unaware.
        let help = <Cli as clap::CommandFactory>::command()
            .render_long_help()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            help.contains("NOT ALLOWED by OpenAI's published terms"),
            "{help}"
        );
    }

    #[test]
    fn resume_flags_and_the_sessions_command() {
        let c =
            Cli::try_parse_from(["sandcrab-agent", "--resume", "20261202-101500-ab12cd"]).unwrap();
        assert_eq!(c.resume.as_deref(), Some("20261202-101500-ab12cd"));
        assert!(!c.continue_last && !c.override_mounts);
        assert_eq!(c.template, None, "no default: a resume uses the stored one");
        let c = Cli::try_parse_from([
            "sandcrab-agent",
            "--continue",
            "--rw",
            "a",
            "--override-mounts",
        ])
        .unwrap();
        assert!(c.continue_last && c.override_mounts && c.resume.is_none());
        assert!(Cli::try_parse_from(["sandcrab-agent", "--continue", "--resume", "x"]).is_err());

        let c = Cli::try_parse_from(["sandcrab-agent", "sessions"]).unwrap();
        assert_eq!(
            c.command,
            Some(Command::Sessions(SessionsArgs { action: None }))
        );
        let c = Cli::try_parse_from(["sandcrab-agent", "sessions", "--state-dir", "/s"]).unwrap();
        assert_eq!(c.state_dir, Some(PathBuf::from("/s")));
        // A task that happens to be the word is still a task.
        let c = Cli::try_parse_from(["sandcrab-agent", "-p", "sessions"]).unwrap();
        assert_eq!(c.command, None);
        assert_eq!(c.prompt.as_deref(), Some("sessions"));
    }

    #[test]
    fn host_names() {
        assert_eq!(host_workspace_name(Path::new("/x/docs/site")), "host-site");
        assert_eq!(
            host_workspace_name(Path::new("/x/My Kit.v2")),
            "host-my-kit-v2"
        );
        assert_eq!(host_workspace_name(Path::new("/")), "host-root");
        assert!(host_workspace_name(Path::new(&"a".repeat(200))).len() <= 56);
    }

    #[test]
    fn landing_page_command_parses() {
        let cli = Cli::try_parse_from([
            "sandcrab-agent",
            "--workspace",
            "landing",
            "--template",
            "ts-dev",
            "--mount-host",
            "docs/site:/kit:ro",
            "--network",
            "unrestricted",
            "--port",
            "5173",
            "--backend",
            "docker",
            "--allow-insecure",
        ])
        .unwrap();
        assert_eq!(cli.workspace.as_deref(), Some("landing"));
        assert_eq!(cli.template.as_deref(), Some("ts-dev"));
        assert_eq!(cli.command, None);
        assert_eq!(cli.mount_hosts.len(), 1);
        assert_eq!(cli.network, Some(NetworkPolicy::Unrestricted));
        assert_eq!(cli.ports, [5173]);
        // Deprecated no-op flag: still parses so existing scripts keep working.
        assert!(cli.allow_insecure);
        #[cfg(feature = "docker")]
        assert_eq!(cli.backend, Some(BackendArg::Docker));
        assert!(cli.prompt.is_none());
        assert_eq!(cli.max_turns, 100);
        assert_eq!(cli.limits(), crate::engine::Limits::default());
    }

    #[test]
    fn one_shot_and_options() {
        let cli = Cli::try_parse_from([
            "sandcrab-agent",
            "-p",
            "build it",
            "-m",
            "lib:/lib:ro",
            "--max-turns",
            "7",
            "--model",
            "claude-opus-5-5",
            "--effort",
            "high",
            "-e",
            "A=1",
            "--cwd",
            "/src",
        ])
        .unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("build it"));
        assert_eq!(cli.mounts[0].workspace, WorkspaceRef::parse("lib"));
        assert_eq!(cli.mounts[0].mode, MountMode::ReadOnly);
        assert_eq!(cli.max_turns, 7);
        let limited = Cli::try_parse_from([
            "sandcrab-agent",
            "--context-window",
            "32000",
            "--compact-at",
            "60",
            "--max-retries",
            "3",
            "--max-wall-secs",
            "60",
            "--max-turn-tokens",
            "500000",
            "--max-turn-cost",
            "1.5",
            "--loop-limit",
            "0",
        ])
        .unwrap();
        let l = limited.limits();
        assert_eq!(
            (l.context.window, l.context.compact_at_pct),
            (Some(32_000), 60)
        );
        assert_eq!(l.context.compact_at(32_000), Some(9_600));
        assert_eq!((l.budget.max_retries, l.budget.loop_limit), (3, 0));
        assert_eq!(l.budget.max_wall, Some(std::time::Duration::from_secs(60)));
        assert_eq!(l.budget.max_tokens, Some(500_000));
        assert_eq!(l.budget.max_cost_usd, Some(1.5));
        assert_eq!(cli.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(cli.provider, None);
        assert_eq!(cli.max_tokens, None);
        assert_eq!(cli.effort.as_deref(), Some("high"));
        assert_eq!(cli.env, [("A".to_owned(), "1".to_owned())]);
        assert_eq!(cli.cwd.as_deref(), Some("/src"));

        assert!(Cli::try_parse_from(["sandcrab-agent", "--effort", "extreme"]).is_err());
        assert!(Cli::try_parse_from(["sandcrab-agent", "--backend", "qemu"]).is_err());
        assert!(Cli::try_parse_from(["sandcrab-agent", "--network", "open"]).is_err());
        assert!(Cli::try_parse_from(["sandcrab-agent", "--mount-host", "x"]).is_err());
        assert!(truthy("YES") && !truthy("0"));
    }
}
