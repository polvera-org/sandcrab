//! The `crab` front end: resolve workspaces (or a stored session to resume), start the
//! sandbox and the session engine, render the engine's events in a REPL or for a one-shot
//! task, tear everything down.
//!
//! The conversation lives in [`crate::engine`]; this module only sends it operations and
//! prints its events.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use sandcrab_sdk::{
    BackendCapabilities, MountMode, SandboxConfig, SandboxError, Sandcrab, WorkspaceBacking,
    WorkspaceClient, WorkspaceMount, WorkspaceRef,
};

use crate::cli::{
    Cli, Command, DEFAULT_TEMPLATE, HostMount, SessionsAction, host_workspace_name, truthy,
};
use crate::cost::UsageTotals;
use crate::engine::timing::{human_us, us};
use crate::engine::{
    self, EngineConfig, EngineHandle, Event, EventKind, Events, ExecutorInfo, SandboxExecutor,
    SessionStorage, ToolExecutor as _, TurnOutcome,
};
use crate::instructions;
use crate::interrupt::Interrupt;
use crate::llm::provider;
use crate::llm::{LlmClient, ProviderId};
use crate::login;
use crate::ports::skills::{
    FileSkillSource, SkillCatalog, SkillEntry, SkillScope, SkillSource as _, SkillStager,
    StagedMount, StagedSkills,
};
use crate::ports::store::{FileSessionStore, JournalWriter, SessionStore};
use crate::prompt::{MountInfo, PromptContext, system_prompt};
use crate::skills::{self, Layout, SkillRoot, Skills};
use crate::store::{
    self, LoadedSession, MountSource, MountSpec, Record, SessionHeader, SessionSpec, SessionSummary,
};
use crate::tools::anthropic_tools;
use crate::ui::Ui;

/// Deprecated, no-op docker opt-in (warned about, otherwise ignored) kept for one release.
pub const DEPRECATED_INSECURE_ENV: &str = "SANDCRAB_ALLOW_INSECURE";
pub const DEPRECATED_INSECURE_WARNING: &str = "warning: --allow-insecure / \
    SANDCRAB_ALLOW_INSECURE is deprecated and has no effect: the docker backend is officially \
    supported and needs no opt-in";

/// Was the deprecated opt-in used? Only decides whether to warn.
pub fn deprecated_opt_in_used(flag: bool, env: Option<&str>) -> bool {
    flag || env.is_some_and(truthy)
}
pub const SSH_HOST_ENV: &str = "SANDCRAB_AGENT_SSH_HOST";
pub const DEFAULT_GUEST_WORKSPACE: &str = "/workspace";

/// Values from a `.env` file (never exported into the process environment).
///
/// `Debug` prints the keys only: values hold secrets such as `ANTHROPIC_API_KEY`.
#[derive(Default, Clone)]
pub struct DotEnv {
    pub path: Option<PathBuf>,
    vars: Vec<(String, String)>,
}

impl std::fmt::Debug for DotEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DotEnv")
            .field("path", &self.path)
            .field(
                "keys",
                &self
                    .vars
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl DotEnv {
    /// Load `explicit`, else the first `.env` from `start` upwards, stopping at the
    /// repository root (a directory containing `.git`).
    pub fn load(explicit: Option<&Path>, start: &Path) -> anyhow::Result<Self> {
        let path = match explicit {
            Some(p) => Some(p.to_owned()),
            None => find_dotenv(start),
        };
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let vars = dotenvy::from_path_iter(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("parsing {}", path.display()))?;
        Ok(Self {
            path: Some(path),
            vars,
        })
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<String> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    /// Process environment first, then the file. Empty values count as unset
    /// ([`crate::names::read`]).
    #[must_use]
    pub fn lookup(&self, key: &str) -> Option<String> {
        self.lookup_with(key, &|k| std::env::var(k).ok())
    }

    /// [`DotEnv::lookup`] with `env` for the process environment.
    #[must_use]
    pub fn lookup_with(&self, key: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        crate::names::read(key, env).or_else(|| crate::names::read(key, &|k| self.get(k)))
    }

    /// The names the file sets, in its order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.vars.iter().map(|(k, _)| k.as_str())
    }
}

/// Say once, on stderr, which removed variable names (`CRABAGENT_*`, no longer read) are
/// set: in the process environment, and in `dot` when there is one.
pub fn say_removed_names(dot: Option<&DotEnv>) {
    let env = crate::names::process_env_names();
    let mut keys = dot.map(DotEnv::keys).into_iter().flatten();
    let file = dot
        .and_then(|d| d.path.as_deref())
        .map(|p| (p, &mut keys as &mut dyn Iterator<Item = &str>));
    if let Some(n) = crate::names::removed_names_notice(env.iter().map(String::as_str), file) {
        eprintln!("{n}");
    }
}

/// A `.env` file must not decide where a key of the process environment is sent.
///
/// Each setting is looked up on its own (environment, then the file), so without this rule
/// a `.env` in a directory someone else wrote could set `SANDCRAB_AGENT_BASE_URL` (or name
/// another key variable with `SANDCRAB_AGENT_API_KEY_ENV`) and receive the key the user exported
/// for something else, with every prompt. The rule: when the key's value comes from the
/// environment, the base URL and the name of the key variable come from the command line,
/// the environment or the provider's default, never from the file. A file that holds the
/// key itself may say where it goes.
///
/// `env` reads the process environment; `base_url_flag` / `key_env_flag`: the setting was
/// given on the command line.
pub fn check_env_file_redirect(
    dot: &DotEnv,
    chosen: &provider::ResolvedProvider,
    base_url_flag: bool,
    key_env_flag: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let set = |v: Option<String>| v.is_some_and(|v| !v.trim().is_empty());
    let key_from_env = chosen.key.is_some() && set(env(&chosen.key_env));
    // A key `/login` saved is the user's own, like an exported one.
    if !key_from_env && !chosen.key_saved {
        return Ok(());
    }
    // A setting set in the environment, or set only in the file (then: its name).
    let in_env = |var: &str| set(env(var));
    let in_file = |var: &str| set(dot.get(var)).then(|| var.to_owned());
    let only_in_file = |var: &str| if in_env(var) { None } else { in_file(var) };
    let mut offending: Option<String> = None;
    if !key_env_flag {
        offending = only_in_file(provider::API_KEY_ENV_ENV);
    }
    if !base_url_flag {
        // The variable the base URL was taken from: the first of these that is set.
        let mut vars = vec![provider::BASE_URL_ENV];
        if chosen.provider == provider::ProviderArg::Anthropic {
            vars.push("ANTHROPIC_BASE_URL");
        }
        if let Some(used) = vars.into_iter().find(|v| in_env(v) || in_file(v).is_some())
            && let Some(name) = only_in_file(used)
        {
            offending = Some(name);
        }
    }
    let Some(var) = offending else {
        return Ok(());
    };
    let file = dot
        .path
        .as_deref()
        .map_or_else(|| ".env".to_owned(), |p| p.display().to_string());
    if !key_from_env {
        return Err(format!(
            "{file} sets {var}, but the key is the one saved by /login: a .env file may not \
             decide where a saved key is sent. Export {var} or pass the flag (--base-url) if \
             that is what you want"
        ));
    }
    Err(format!(
        "{file} sets {var}, but the key (${key}) comes from the environment: a .env file \
         may not decide where an exported key is sent. Export {var} or pass the flag \
         (--base-url / --api-key-env) if that is what you want, or put the key in the same \
         file",
        key = chosen.key_env
    ))
}

#[must_use]
pub fn find_dotenv(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        let p = dir.join(".env");
        if p.is_file() {
            return Some(p);
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    None
}

/// Which stored session to resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    /// `--resume <id>`.
    Id(String),
    /// `--continue`: the most recent session with the mounts asked for, or, when none are
    /// asked for, the most recent one started from [`SessionOptions::dir`].
    Latest,
}

pub use crate::engine::RESUME_NOTE;

/// Everything a session needs besides the backend and the model.
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    pub host_owned: crate::host_mode::HostOwned,
    pub workspace: Option<String>,
    /// Empty: [`DEFAULT_TEMPLATE`], or the stored session's on a resume.
    pub template: String,
    pub mounts: Vec<WorkspaceMount>,
    pub host_mounts: Vec<HostMount>,
    pub cwd: Option<String>,
    pub network: Option<sandcrab_sdk::NetworkPolicy>,
    pub ports: Vec<u16>,
    pub env: Vec<(String, String)>,
    pub max_turns: u32,
    /// The context window and what one prompt may spend.
    pub limits: crate::engine::Limits,
    /// Continue a stored session instead of starting a new one.
    pub resume: Option<ResumeTarget>,
    /// On a resume: accept mounts that differ from the stored ones.
    pub override_mounts: bool,
    /// Host directory the command was started from (stored with the session; what
    /// `--continue` without mounts matches on).
    pub dir: PathBuf,
    /// One-shot task; `None` = REPL.
    pub prompt: Option<String>,
    /// One-shot only: seconds to keep the sandbox up after the task (0 = destroy at once).
    pub keep_alive_secs: u64,
    /// `user@host` for the port-forward hint.
    pub ssh_host: Option<String>,
    pub quiet: bool,
    /// Print timing marks (`--timings`).
    pub timings: bool,
    /// When the process started, for the start-up marks.
    pub process_start: Option<Instant>,
    /// What `/login`, `/logout` and `/model` need. `None` (tests, library use): the
    /// commands say they are not available.
    pub account: Option<crate::login::Account>,
}

impl SessionOptions {
    /// Fails when a `--rw` / `--ro` directory is missing or two of them share a guest path.
    pub fn from_cli(cli: &Cli) -> anyhow::Result<Self> {
        let host_mounts = cli.host_mounts().map_err(anyhow::Error::msg)?;
        let resume = match (&cli.resume, cli.continue_last) {
            (Some(id), _) => Some(ResumeTarget::Id(id.clone())),
            (None, true) => Some(ResumeTarget::Latest),
            (None, false) => None,
        };
        if cli.override_mounts && resume.is_none() {
            bail!("--override-mounts only applies to --resume / --continue");
        }
        Ok(Self {
            host_owned: cli.startup_owned(None)?,
            workspace: cli.workspace.clone(),
            template: cli.template.clone().unwrap_or_default(),
            mounts: cli.mounts.clone(),
            host_mounts,
            cwd: cli.cwd.clone(),
            network: cli.network,
            ports: cli.ports.clone(),
            env: cli.env.clone(),
            max_turns: cli.max_turns,
            limits: cli.limits(),
            resume,
            override_mounts: cli.override_mounts,
            dir: std::env::current_dir()
                .and_then(std::fs::canonicalize)
                .unwrap_or_default(),
            prompt: cli.prompt.clone(),
            keep_alive_secs: cli.keep_alive,
            ssh_host: None,
            quiet: false,
            timings: cli.timings,
            process_start: None,
            account: None,
        })
    }
}

/// The result of a finished session.
#[derive(Debug, Clone)]
pub struct SessionReport {
    pub exit_code: u8,
    pub outcome: Option<TurnOutcome>,
    /// The session id (`--resume <id>` continues it).
    pub session_id: String,
    /// The session's journal, when it was saved.
    pub journal: Option<PathBuf>,
    /// Usage of the whole session, earlier runs of a resumed one included.
    pub usage_summary: String,
    pub sandbox_id: String,
}

/// Register `host` as a workspace (or reuse the existing registration of the same
/// canonical directory); returns its name. A directory inside or containing another
/// workspace is refused (nested workspaces are unsafe) with a hint to mount the existing
/// workspace instead.
pub fn ensure_host_workspace(ws: &WorkspaceClient, host: &Path) -> anyhow::Result<String> {
    let canon = std::fs::canonicalize(host)
        .with_context(|| format!("--mount-host: cannot resolve {}", host.display()))?;
    let all = ws.list()?;
    if let Some(w) = all
        .iter()
        .find(|w| matches!(&w.backing, WorkspaceBacking::HostDir(p) if *p == canon))
    {
        return Ok(w.name.clone());
    }
    for w in all.iter().filter(|w| w.backing.is_dir()) {
        let p = w.backing.path();
        if let Ok(sub) = canon.strip_prefix(p) {
            bail!(
                "--mount-host {}: it is inside workspace `{}` ({}); nested workspaces are \
                 refused. Mount the parent instead, e.g. `--mount {}:/parent:ro`, and use \
                 `/parent/{}` in the sandbox",
                canon.display(),
                w.name,
                p.display(),
                w.name,
                sub.display()
            );
        }
        if p.starts_with(&canon) {
            bail!(
                "--mount-host {}: it contains workspace `{}` ({}); nested workspaces are \
                 refused. Mount `{}` with `--mount {}:<guest_path>` instead, or remove it \
                 first with `sandcrab workspace rm {}`",
                canon.display(),
                w.name,
                p.display(),
                w.name,
                w.name,
                w.name
            );
        }
    }
    let taken: HashSet<&str> = all.iter().map(|w| w.name.as_str()).collect();
    let base = host_workspace_name(&canon);
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(name.as_str()) {
        name = format!("{base}-{n}");
        n += 1;
    }
    ws.register_host_dir(&name, &canon)
        .with_context(|| format!("registering {} as workspace `{name}`", canon.display()))?;
    Ok(name)
}

/// Create the named workspace if it does not exist. Returns `true` if created.
pub fn ensure_workspace(ws: &WorkspaceClient, name: &str) -> anyhow::Result<bool> {
    match ws.get(WorkspaceRef::parse(name)) {
        Ok(_) => Ok(false),
        Err(SandboxError::NotFound { .. }) => {
            ws.create(name)
                .with_context(|| format!("creating workspace `{name}`"))?;
            Ok(true)
        }
        Err(e) => Err(e.into()),
    }
}

fn describe_workspace(ws: &WorkspaceClient, r: &WorkspaceRef) -> String {
    match ws.get(r.clone()) {
        Ok(w) => match &w.backing {
            WorkspaceBacking::HostDir(p) => {
                format!("host directory {} (workspace `{}`)", p.display(), w.name)
            }
            _ => format!("persistent workspace `{}`", w.name),
        },
        Err(_) => format!("workspace {r}"),
    }
}

/// Two mounts on one guest path can never work: say so before anything is spawned.
/// `mounts` is `(guest path, what it is)`.
pub fn check_guest_paths(mounts: &[(PathBuf, String)]) -> anyhow::Result<()> {
    for (i, (guest, what)) in mounts.iter().enumerate() {
        if let Some((_, first)) = mounts[..i].iter().find(|(g, _)| g == guest) {
            bail!(
                "two mounts target `{}`: {first} and {what}; give one of them another guest path",
                guest.display()
            );
        }
    }
    Ok(())
}

/// The mounts `opts` asks for, in the form they are stored with a session. Host directories
/// are canonical (absolute when they no longer exist).
#[must_use]
pub fn mount_specs(opts: &SessionOptions) -> Vec<MountSpec> {
    let mut out = Vec::new();
    if let Some(name) = &opts.workspace {
        out.push(MountSpec {
            source: MountSource::Primary {
                workspace: name.clone(),
            },
            guest: PathBuf::from(opts.cwd.as_deref().unwrap_or(DEFAULT_GUEST_WORKSPACE)),
            read_only: false,
        });
    }
    for m in &opts.mounts {
        out.push(MountSpec {
            source: MountSource::Workspace {
                workspace: m.workspace.to_string(),
            },
            guest: m.guest_path.clone(),
            read_only: m.mode == MountMode::ReadOnly,
        });
    }
    for h in &opts.host_mounts {
        let host = std::fs::canonicalize(&h.host)
            .or_else(|_| std::path::absolute(&h.host))
            .unwrap_or_else(|_| h.host.clone());
        out.push(MountSpec {
            source: MountSource::Host { host },
            guest: h.guest.clone(),
            read_only: h.mode == MountMode::ReadOnly,
        });
    }
    out
}

fn mount_list(mounts: &[MountSpec]) -> String {
    if mounts.is_empty() {
        return "    (none)".into();
    }
    mounts
        .iter()
        .map(|m| format!("    {m}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Find the session `opts.resume` names and point `opts` at it: what the command line
/// left open (mounts, template, network, working directory, ports) comes from the stored
/// session. `None` when no resume was asked for.
///
/// Refused: mounts on the command line that differ from the stored ones (unless
/// `override_mounts`), and a mounted host directory that no longer exists.
pub fn resolve_resume(
    sessions: &Path,
    opts: &mut SessionOptions,
) -> anyhow::Result<Option<LoadedSession>> {
    let Some(target) = opts.resume.clone() else {
        return Ok(None);
    };
    let asked = mount_specs(opts);
    let loaded = match target {
        ResumeTarget::Id(id) => store::load_id(sessions, &id)?,
        ResumeTarget::Latest => {
            let all = store::list(sessions)?;
            let found = all.iter().find(|s| {
                if asked.is_empty() {
                    !opts.dir.as_os_str().is_empty() && s.spec.dir == opts.dir
                } else {
                    store::same_mounts(&s.spec.mounts, &asked)
                }
            });
            let Some(found) = found else {
                let which = if asked.is_empty() {
                    format!("was started from {}", opts.dir.display())
                } else {
                    "has the mounts of this command line".to_owned()
                };
                bail!(
                    "--continue: no stored session {which} (`crab sessions` lists them, \
                     --resume <id> picks one)"
                );
            };
            store::load_id(sessions, &found.id)?
        }
    };
    let (id, spec) = (&loaded.header.id, &loaded.spec);
    if asked.is_empty() {
        opts.workspace = None;
        for m in &spec.mounts {
            let mode = if m.read_only {
                MountMode::ReadOnly
            } else {
                MountMode::ReadWrite
            };
            match &m.source {
                MountSource::Primary { workspace } => opts.workspace = Some(workspace.clone()),
                MountSource::Workspace { workspace } => opts.mounts.push(WorkspaceMount {
                    workspace: WorkspaceRef::parse(workspace),
                    guest_path: m.guest.clone(),
                    mode,
                    sync: None,
                }),
                MountSource::Host { host } => opts.host_mounts.push(HostMount {
                    host: host.clone(),
                    guest: m.guest.clone(),
                    mode,
                }),
            }
        }
    }
    if opts.template.is_empty() {
        opts.template.clone_from(&spec.template);
    }
    if opts.network.is_none() {
        opts.network = spec.network.as_deref().and_then(|n| n.parse().ok());
    }
    if opts.cwd.is_none() {
        opts.cwd.clone_from(&spec.cwd);
    }
    if opts.ports.is_empty() {
        opts.ports.clone_from(&spec.ports);
    }
    let now = mount_specs(opts);
    if !store::same_mounts(&now, &spec.mounts) && !opts.override_mounts {
        bail!(
            "session {id} was started with other mounts than this command line asks for.\n  \
             stored:\n{}\n  asked for:\n{}\nLeave the mount flags out to use the stored ones, \
             or pass --override-mounts to resume with the ones given here",
            mount_list(&spec.mounts),
            mount_list(&now)
        );
    }
    for m in &now {
        if let MountSource::Host { host } = &m.source
            && !host.is_dir()
        {
            bail!(
                "session {id}: the directory mounted at {} no longer exists: {}. Put it back, \
                 or resume with the mounts you want and --override-mounts",
                m.guest.display(),
                host.display()
            );
        }
    }
    Ok(Some(loaded))
}

/// A resumed session continues on the provider it ran on: a history written through one
/// wire API (thinking signatures, reasoning details, tool-call ids) is not valid on
/// another. A different provider is refused; a different base URL is a warning, returned.
/// Sessions from before the provider was recorded ran on Anthropic.
pub(crate) fn check_resumed_provider(
    id: &str,
    header: &SessionHeader,
    now: &ProviderId,
) -> anyhow::Result<Option<String>> {
    if now.name.is_empty() {
        return Ok(None); // a test double
    }
    let recorded = if header.provider.is_empty() {
        "anthropic"
    } else {
        header.provider.as_str()
    };
    // The Console preset's name, in journals written before OpenCode Go: the same provider
    // now (one notice per process, shared with the settings and the flag).
    let stored = if recorded == crate::llm::opencode_go::LEGACY_NAME {
        crate::llm::opencode_go::legacy_notice();
        crate::llm::opencode_go::NAME
    } else {
        recorded
    };
    // `codex` was removed: its sessions continue on `chatgpt`, the same models through
    // crab's own sign-in (their reasoning items stay behind: [`move_codex_session`]).
    if stored == REMOVED_CODEX {
        if now.name == "chatgpt" {
            return Ok(Some(format!(
                "notice: session {id} ran on provider codex, which was removed; it continues \
                 on provider chatgpt"
            )));
        }
        bail!(
            "session {id} ran on provider codex, which was removed: resume it with \
             --provider chatgpt (sign in first with `crab login chatgpt`)"
        );
    }
    if stored != now.name {
        bail!(
            "session {id} ran on provider {stored}; this run uses {}. A history is not \
             portable between providers: resume it with --provider {stored} (or \
             SANDCRAB_AGENT_PROVIDER){}",
            now.name,
            if header.base_url.is_empty() {
                String::new()
            } else {
                format!(" (it used {})", header.base_url)
            }
        );
    }
    let moved = (!header.base_url.is_empty() && header.base_url != now.base_url).then(|| {
        format!(
            "warning: the session used {} at {}, this run uses {}",
            recorded, header.base_url, now.base_url
        )
    });
    Ok(moved)
}

/// The provider name of journals written by the removed `--provider codex`.
pub(crate) const REMOVED_CODEX: &str = "codex";

/// A `codex` session resumed on `chatgpt` (checked by [`check_resumed_provider`]): its
/// reasoning items are dropped ([`drop_codex_reasoning`]) and the journal records the move,
/// with the history as it now is. A later resume then reads a `chatgpt` session and keeps
/// the reasoning of the turns run on `chatgpt`. Nothing to do for any other session.
pub(crate) fn move_codex_session(
    loaded: &mut LoadedSession,
    writer: &mut dyn JournalWriter,
    now: &ProviderId,
) -> Result<(), store::StoreError> {
    if loaded.header.provider != REMOVED_CODEX || now.name.is_empty() {
        return Ok(());
    }
    drop_codex_reasoning(&loaded.header, &mut loaded.messages);
    writer.append(&Record::Step(store::StepRecord {
        ts: store::now_ts(),
        turn: loaded.turns,
        step: 0,
        model: loaded.model.clone(),
        base: 0,
        messages: std::borrow::Cow::Borrowed(&loaded.messages),
        totals: loaded.totals.clone(),
        compaction: None,
        provider: Some(store::ProviderMove {
            provider: now.name.clone(),
            base_url: now.base_url.clone(),
        }),
    }))?;
    loaded.header.provider.clone_from(&now.name);
    loaded.header.base_url.clone_from(&now.base_url);
    Ok(())
}

/// A `codex` session's stored reasoning items were encrypted for the ChatGPT-backed
/// endpoint, not for the API `chatgpt` calls: they are not sent again. The visible history
/// (text, tool calls, results) is kept.
fn drop_codex_reasoning(header: &SessionHeader, messages: &mut [serde_json::Value]) {
    if header.provider != REMOVED_CODEX {
        return;
    }
    let key = crate::llm::openai_responses::request::REASONING_ITEM_KEY;
    for m in messages {
        if let Some(blocks) = m["content"].as_array_mut() {
            for b in blocks {
                if let Some(o) = b.as_object_mut() {
                    o.remove(key);
                }
            }
        }
    }
}

/// A resumed session's workspaces must still be there: `-w` would otherwise quietly create
/// an empty one in place of the one the conversation is about.
fn check_resumed_workspaces(
    ws: &WorkspaceClient,
    id: &str,
    mounts: &[MountSpec],
) -> anyhow::Result<()> {
    for m in mounts {
        let (MountSource::Primary { workspace } | MountSource::Workspace { workspace }) = &m.source
        else {
            continue;
        };
        match ws.get(WorkspaceRef::parse(workspace)) {
            Ok(_) => {}
            Err(SandboxError::NotFound { .. }) => bail!(
                "session {id}: workspace `{workspace}` (mounted at {}) no longer exists. Resume \
                 with the mounts you want and --override-mounts",
                m.guest.display()
            ),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// `crab sessions`: one block per stored session, most recently active first.
#[must_use]
pub fn format_sessions(all: &[SessionSummary]) -> String {
    let mut out = String::new();
    for s in all {
        let when = chrono::DateTime::parse_from_rfc3339(&s.last_active).map_or_else(
            |_| s.last_active.clone(),
            |t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        );
        out.push_str(&format!(
            "{}  {when}  {} turn{}  {}  {}",
            s.id,
            s.turns,
            if s.turns == 1 { "" } else { "s" },
            s.spec.template,
            s.spec.dir.display()
        ));
        if let Some(title) = &s.title {
            out.push_str("  ");
            out.push_str(title);
        }
        out.push('\n');
        for m in &s.spec.mounts {
            out.push_str(&format!("    {m}\n"));
        }
    }
    out
}

fn spawn_error(template: &str, message: &str) -> anyhow::Error {
    anyhow::anyhow!("spawning a `{template}` sandbox: {message}")
}

/// Run a whole session on `sc` with `llm`. Destroys the sandbox before returning.
///
/// The sandbox is spawned while the session starts: mounts are validated first (so their
/// errors are immediate), then the spawn runs next to the engine, and only the first tool
/// call waits for it. One exception: with `--port`, the system prompt names the host
/// addresses, which exist only after the spawn, so the session waits for the sandbox.
pub async fn run_session(
    sc: &Sandcrab,
    llm: Arc<dyn LlmClient>,
    mut opts: SessionOptions,
    intr: &Interrupt,
) -> anyhow::Result<SessionReport> {
    let mut ui = if opts.quiet {
        Ui::quiet()
    } else {
        Ui::default()
    };
    ui.timings = opts.timings;
    let ws = sc.workspaces();

    // 0. A stored session to continue: it says which mounts this run has. Its journal is
    // opened (and locked) before anything is spawned.
    let sessions = store::sessions_dir(sc.state_dir());
    let session_store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions.clone()));
    let resumed = match resolve_resume(&sessions, &mut opts)? {
        Some(mut loaded) => {
            let id = loaded.header.id.clone();
            check_resumed_workspaces(&ws, &id, &mount_specs(&opts))?;
            let mut storage =
                SessionStorage::resume(Arc::clone(&session_store), &id, loaded.valid_len)?;
            ui.info(&format!(
                "resuming session {id}: {} turn(s), {} message(s)",
                loaded.turns,
                loaded.messages.len()
            ));
            if loaded.truncated {
                ui.line(
                    "warning: the session's journal ended in an incomplete record (a crash \
                     while it was written); that record is dropped",
                );
            }
            check_resumed_provider(&id, &loaded.header, &llm.provider())?
                .into_iter()
                .for_each(|w| ui.line(&w));
            move_codex_session(&mut loaded, storage.journal_mut(), &llm.provider())?;
            if loaded.model != llm.model() {
                ui.line(&format!(
                    "warning: the session ran on model {}, this run uses {}",
                    loaded.model,
                    llm.model()
                ));
            }
            Some((loaded, storage))
        }
        None => None,
    };
    if opts.template.is_empty() {
        opts.template = DEFAULT_TEMPLATE.to_owned();
    }
    // A caller that does not say where it runs from leaves a resumed session where it was.
    if opts.dir.as_os_str().is_empty()
        && let Some((loaded, _)) = &resumed
    {
        opts.dir.clone_from(&loaded.spec.dir);
    }
    let spec = SessionSpec {
        dir: opts.dir.clone(),
        template: opts.template.clone(),
        backend: sc.backend_kind().to_string(),
        network: opts.network.map(|n| n.to_string()),
        cwd: opts.cwd.clone(),
        ports: opts.ports.clone(),
        mounts: mount_specs(&opts),
    };

    // 1. Mounts.
    let mut mounts = Vec::new();
    let mut labels: Vec<(PathBuf, String)> = Vec::new();
    let mut infos: Vec<MountInfo> = Vec::new();
    let mut cwd = opts.cwd.clone();
    if let Some(name) = &opts.workspace {
        let created = ensure_workspace(&ws, name)?;
        let guest = opts
            .cwd
            .clone()
            .unwrap_or_else(|| DEFAULT_GUEST_WORKSPACE.to_owned());
        cwd.get_or_insert_with(|| guest.clone());
        labels.push((PathBuf::from(&guest), format!("workspace `{name}`")));
        mounts.push(WorkspaceMount {
            workspace: WorkspaceRef::parse(name),
            guest_path: PathBuf::from(&guest),
            mode: MountMode::ReadWrite,
            sync: None,
        });
        if created {
            ui.info(&format!("created workspace `{name}`"));
        }
    }
    for m in &opts.mounts {
        labels.push((m.guest_path.clone(), format!("workspace {}", m.workspace)));
        mounts.push(m.clone());
    }
    for h in &opts.host_mounts {
        labels.push((
            h.guest.clone(),
            format!("host directory {}", h.host.display()),
        ));
    }
    check_guest_paths(&labels)?;
    for h in &opts.host_mounts {
        let name = ensure_host_workspace(&ws, &h.host)?;
        mounts.push(WorkspaceMount {
            workspace: WorkspaceRef::parse(&name),
            guest_path: h.guest.clone(),
            mode: h.mode,
            sync: None,
        });
    }
    // Skills: `.agents/skills` of the mounted host directories, and the user's own directory,
    // mounted read-only outside the session's mount list (adding a skill must not make a
    // stored session's mounts differ, and the system prompt stays the same).
    let (skills, user_skills) = if opts.host_owned.skills {
        // Host-owned: no discovery, no staging; the host supplies the index itself.
        (SkillCatalog::default().index(), None)
    } else {
        find_skills(&ws, &opts, sc.state_dir(), &mounts, &mut ui)
    };
    for m in &mounts {
        infos.push(MountInfo {
            guest_path: m.guest_path.display().to_string(),
            read_only: m.mode == MountMode::ReadOnly,
            description: describe_workspace(&ws, &m.workspace),
        });
    }
    if cwd.is_none() {
        cwd = crate::cli::default_cwd(&mounts);
    }

    // Project instruction files of the mounted host directories, read here on the host.
    let roots: Vec<(PathBuf, String)> = opts
        .host_mounts
        .iter()
        .map(|h| (h.host.clone(), h.guest.display().to_string()))
        .collect();
    let found = instructions::load(&roots);
    for f in &found.files {
        ui.info(&format!("project instructions: {}", f.describe()));
    }
    for s in &found.skipped {
        ui.line(&format!("warning: project instructions not loaded: {s}"));
    }

    // 2. Spawn, next to the session.
    // No TTL: the sandbox lives as long as the session, which destroys it when it ends. A
    // session idle past the default TTL would otherwise lose its sandbox under it (#24).
    let mut config = SandboxConfig::from_template(&opts.template).ttl(None);
    config.mounts.clone_from(&mounts);
    config.mounts.extend(user_skills);
    config.default_cwd = cwd.as_ref().map(PathBuf::from);
    // Caches go into the managed workspace at the cwd, so `npm i`, `uv sync` or a
    // Playwright browser download survive across sessions ($HOME does not). Not into a
    // host directory: that is the user's repo. --env wins.
    let cache_dir = workspace_cache_dir(&ws, &mounts, cwd.as_deref());
    if let Some(dir) = &cache_dir {
        for (k, v) in cache_env(dir) {
            config.env.insert(k, v);
        }
    }
    config.env.extend(opts.env.iter().cloned());
    if let Some(n) = opts.network {
        config = config.network(n);
    }
    for p in &opts.ports {
        config = config.port(*p);
    }
    let template = sc.templates().get(&opts.template).ok();
    let network = match opts.network {
        Some(n) => n.to_string(),
        None => template.as_ref().map_or_else(
            || "template default".into(),
            |t| t.manifest.network.default_policy.to_string(),
        ),
    };
    // Same precedence as the spawn: --cwd, the first read-write mount, the first mount, the
    // template's workdir.
    let cwd = cwd.or_else(|| {
        template
            .as_ref()
            .map(|t| t.manifest.workspace.workdir.display().to_string())
    });
    ui.info(&backend_line(
        &sc.backend_kind().to_string(),
        sc.backend_capabilities(),
        enforces_disk_limit(sc),
    ));
    ui.info(&format!("spawning `{}` sandbox…", opts.template));

    let (slot, exec) = SandboxExecutor::pending();
    let spawn = async move {
        let spawned = sc.spawn(config).await;
        slot.fulfil(spawned.map_err(|e| format!("{:#}", anyhow::Error::from(e))));
    };
    let front = Front {
        ui,
        template: opts.template.clone(),
        model: llm.model().to_owned(),
        network,
        infos,
        ssh_host: opts.ssh_host.clone(),
        lifetime: match (opts.prompt.is_some(), opts.keep_alive_secs) {
            (false, _) => "",
            (true, 0) => "  — live only while the task runs (--keep-alive SECS to hold it)",
            (true, _) => "  — live while the task runs and during --keep-alive",
        },
        session: String::new(),
        journal: None,
        context: None,
        usage: resumed
            .as_ref()
            .map(|(r, _)| r.totals.clone())
            .unwrap_or_default(),
        sandbox: None,
        spawn_error: None,
        destroyed: None,
        account: opts.account.clone(),
        running: Vec::new(),
    };
    let start = Start {
        cwd,
        cache_dir,
        state_root: sc.state_dir().to_path_buf(),
        sessions,
        spec,
        preamble: found.render(),
        skills,
        resumed,
    };
    let session = drive(front, Arc::new(exec), llm, &opts, start, intr);
    tokio::pin!(spawn, session);
    let mut spawned = false;
    loop {
        tokio::select! {
            () = &mut spawn, if !spawned => spawned = true,
            report = &mut session => {
                if !spawned {
                    spawn.await;
                }
                return report;
            }
            sig = intr.terminated() => {
                // The front end is not waited for (the REPL may be blocked reading a
                // terminal that is gone); dropping it closes the engine, which destroys
                // its sandbox. A spawn in flight is waited for: only a sandbox that is up
                // can be destroyed, and the caller's `Sandcrab::shutdown` does that next.
                if !spawned {
                    spawn.await;
                }
                bail!("terminated by signal {sig}");
            }
        }
    }
}

/// The terminal side of a session: renders the engine's events and keeps what the REPL
/// commands need (usage, ports).
struct Front {
    ui: Ui,
    template: String,
    model: String,
    network: String,
    infos: Vec<MountInfo>,
    ssh_host: Option<String>,
    lifetime: &'static str,
    session: String,
    /// The journal of the session, when it is being saved.
    journal: Option<PathBuf>,
    usage: UsageTotals,
    /// How full the context window was at the last model response or compaction.
    context: Option<crate::engine::ContextUsage>,
    sandbox: Option<ExecutorInfo>,
    spawn_error: Option<String>,
    /// The sandbox the engine destroyed at close.
    destroyed: Option<String>,
    /// For `/login`, `/logout`, `/model`.
    account: Option<crate::login::Account>,
    /// Tool calls started and not finished, for the "still running" lines.
    running: Vec<RunningCall>,
}

/// A tool call under way. A line says so once it has run for [`RUNNING_FIRST`], then every
/// [`RUNNING_EVERY`]: a quick call never shows one, a long command is not mistaken for a
/// hung session.
/// Ctrl-C at the prompt: notes whether the line held text, and lets the editor interrupt as
/// always (`None` keeps the default action).
struct NoteClearedText(Arc<AtomicBool>);

impl rustyline::ConditionalEventHandler for NoteClearedText {
    fn handle(
        &self,
        _: &rustyline::Event,
        _: rustyline::RepeatCount,
        _: bool,
        ctx: &rustyline::EventContext,
    ) -> Option<rustyline::Cmd> {
        self.0.store(!ctx.line().is_empty(), Ordering::Relaxed);
        None
    }
}

struct RunningCall {
    id: String,
    name: String,
    input: serde_json::Value,
    started: tokio::time::Instant,
    next_line: tokio::time::Instant,
}

const RUNNING_FIRST: Duration = Duration::from_secs(3);
const RUNNING_EVERY: Duration = Duration::from_secs(30);

impl Front {
    /// When the next "still running" line is due, if any call is under way.
    fn next_running_line(&self) -> Option<tokio::time::Instant> {
        self.running.iter().map(|r| r.next_line).min()
    }

    /// Print the "still running" lines that are due at `now`.
    fn report_running(&mut self, now: tokio::time::Instant) {
        for r in &mut self.running {
            if r.next_line <= now {
                let secs = now.saturating_duration_since(r.started).as_secs();
                self.ui.running(&r.name, &r.input, secs);
                r.next_line = now + RUNNING_EVERY;
            }
        }
    }

    /// The banner, printed when the sandbox is up.
    fn banner(&mut self, info: &ExecutorInfo) {
        let ui = &mut self.ui;
        ui.line(&format!(
            "{} {}  template {}  backend {}  model {}",
            ui.bold("🦀 sandbox"),
            info.id,
            info.template,
            info.backend,
            self.model
        ));
        ui.info(&format!("   cwd {}  network {}", info.cwd, self.network));
        for m in &self.infos {
            ui.info(&format!(
                "   mount {} ({}) — {}",
                m.guest_path,
                if m.read_only { "ro" } else { "rw" },
                m.description
            ));
        }
        for (guest, host) in &info.ports {
            ui.line(&format!(
                "   port {host} → {guest}  (http://{host}){}",
                self.lifetime
            ));
            if let (Some(h), Some(hp)) = (&self.ssh_host, host.rsplit(':').next()) {
                ui.info(&format!("     tunnel: ssh -L {hp}:127.0.0.1:{hp} {h}"));
            }
        }
        ui.info(&format!("   session {}", self.session));
        ui.timing(&format!("sandbox ready in {}", human_us(us(info.spawn))));
    }

    /// Render one event; returns the outcome when it ends a turn.
    fn on_event(&mut self, ev: Event) -> Option<TurnOutcome> {
        match &ev.kind {
            EventKind::Ready { startup: Some(d) } => {
                self.ui.timing(&format!(
                    "engine ready {} after process start",
                    human_us(us(*d))
                ));
            }
            EventKind::SandboxReady { info } => {
                self.banner(info);
                self.sandbox = Some(info.clone());
            }
            EventKind::SandboxFailed { message } => self.spawn_error = Some(message.clone()),
            EventKind::ToolCallStarted { id, name, input } => {
                let now = tokio::time::Instant::now();
                self.running.push(RunningCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    started: now,
                    next_line: now + RUNNING_FIRST,
                });
            }
            EventKind::ToolCallFinished { outcome, .. } => {
                self.running.retain(|r| r.id != outcome.id);
            }
            EventKind::TurnFinished { .. } => self.running.clear(),
            EventKind::Usage {
                model,
                usage,
                context,
                ..
            } => {
                self.usage.add(model, usage);
                self.context = Some(*context);
            }
            EventKind::Compacted {
                tokens_after,
                window,
                ..
            } => {
                self.context = Some(crate::engine::ContextUsage {
                    used: *tokens_after,
                    window: *window,
                });
            }
            EventKind::Closed {
                sandbox,
                destroy_error,
            } => {
                if let Some(e) = destroy_error {
                    self.ui.line(&format!("warning: {e}"));
                } else if let Some(id) = sandbox {
                    self.ui.info(&format!("sandbox {id} destroyed"));
                    self.destroyed = Some(id.clone());
                }
            }
            _ => {}
        }
        // The turn of a session whose sandbox could not start is cancelled by the session
        // itself; the spawn error is what the person needs to read, not "interrupted".
        let spawn_failed_cancel = self.spawn_error.is_some()
            && matches!(
                ev.kind,
                EventKind::TurnFinished {
                    outcome: TurnOutcome::Interrupted,
                    ..
                }
            );
        if !spawn_failed_cancel {
            self.ui.render(&ev.kind);
        }
        match ev.kind {
            EventKind::TurnFinished { outcome, .. } => Some(outcome),
            _ => None,
        }
    }

    /// Run one user turn: send the prompt, render its events, map Ctrl-C to `Cancel`.
    async fn turn(
        &mut self,
        engine: &EngineHandle,
        events: &mut Events,
        prompt: &str,
        intr: &Interrupt,
    ) -> anyhow::Result<TurnOutcome> {
        let mut base = intr.count();
        engine.prompt(prompt)?;
        let mut cancelled = false;
        loop {
            tokio::select! {
                ev = events.recv() => {
                    let Some(ev) = ev else {
                        bail!("the session engine stopped unexpectedly");
                    };
                    let done = self.on_event(ev);
                    if self.spawn_error.is_some() && !cancelled {
                        // No sandbox, no session: stop the model request that is under way.
                        cancelled = true;
                        let _ = engine.cancel();
                    }
                    if let Some(outcome) = done {
                        return match &self.spawn_error {
                            Some(m) => Err(spawn_error(&self.template, m)),
                            None => Ok(outcome),
                        };
                    }
                }
                // Every Ctrl-C is a cancel: the second one ends the engine's wait for the
                // tool calls to stop.
                () = intr.beyond(base) => {
                    base = intr.count();
                    cancelled = true;
                    let _ = engine.cancel();
                }
                () = async {
                    match self.next_running_line() {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                } => self.report_running(tokio::time::Instant::now()),
            }
        }
    }

    /// Render events until `stop` matches one (or the engine is gone).
    async fn until(&mut self, events: &mut Events, stop: impl Fn(&EventKind) -> bool) {
        while let Some(ev) = events.recv().await {
            let hit = stop(&ev.kind);
            self.on_event(ev);
            if hit {
                break;
            }
        }
    }

    /// One-shot `--keep-alive`: keep the sandbox (and its ports) up until the timeout or
    /// Ctrl-C.
    async fn hold(&mut self, secs: u64, intr: &Interrupt) {
        let urls: Vec<String> = self
            .sandbox
            .iter()
            .flat_map(|s| s.ports.iter())
            .map(|(_, host)| format!("http://{host}"))
            .collect();
        let what = if urls.is_empty() {
            String::new()
        } else {
            format!(" — {}", urls.join(", "))
        };
        self.ui.line(&format!(
            "⏸ keeping the sandbox up for {secs}s{what} (Ctrl-C to stop)"
        ));
        let base = intr.count();
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(secs)) => {}
            () = intr.beyond(base) => {}
        }
    }

    async fn repl(
        &mut self,
        engine: &EngineHandle,
        events: &mut Events,
        intr: &Interrupt,
        history: &Path,
        process_start: Option<Instant>,
    ) -> anyhow::Result<()> {
        use rustyline::ExternalPrinter as _;
        use rustyline::error::ReadlineError;

        let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
        let _ = ed.load_history(history);
        // Ctrl-C keeps its usual action; the handler only notes whether it threw away text.
        let cleared_text = Arc::new(AtomicBool::new(false));
        ed.bind_sequence(
            rustyline::KeyEvent::ctrl('C'),
            rustyline::EventHandler::Conditional(Box::new(NoteClearedText(cleared_text.clone()))),
        );
        // Prints above the prompt while the editor owns the terminal (the sandbox banner
        // arrives while the user may already be typing). Without a terminal there is no
        // prompt to protect and output goes straight to stdout.
        let mut printer = ed.create_external_printer().ok();
        self.ui.info("type a task, /help for commands");
        if let Some(t) = process_start {
            self.ui.timing(&format!(
                "prompt ready {} after process start",
                human_us(us(t.elapsed()))
            ));
        }
        let mut live = true;
        let mut idle_interrupt = false;
        loop {
            while let Ok(ev) = events.try_recv() {
                self.on_event(ev);
            }
            if let Some(m) = &self.spawn_error {
                return Err(spawn_error(&self.template, m));
            }
            cleared_text.store(false, Ordering::Relaxed);
            let mut read = tokio::task::spawn_blocking(move || {
                let r = ed.readline("\ncrab› ");
                (ed, r)
            });
            let (e, line) = loop {
                tokio::select! {
                    r = &mut read => break r.context("line editor task")?,
                    ev = events.recv(), if live => {
                        let Some(ev) = ev else {
                            live = false;
                            continue;
                        };
                        self.ui.begin_capture();
                        self.on_event(ev);
                        if let Some(m) = &self.spawn_error {
                            let e = spawn_error(&self.template, m);
                            self.ui.line(&format!("error: {e:#} (press Enter to exit)"));
                        }
                        let text = self.ui.end_capture();
                        if text.is_empty() {
                            continue;
                        }
                        match &mut printer {
                            Some(p) => {
                                let _ = p.print(text);
                            }
                            None => self.ui.raw(&text),
                        }
                    }
                }
            };
            ed = e;
            if let Some(m) = &self.spawn_error {
                return Err(spawn_error(&self.template, m));
            }
            let line = match line {
                Ok(l) => l,
                Err(ReadlineError::Interrupted) => {
                    // Ctrl-C that throws away typed text only clears the line. At an empty
                    // prompt the first one says how to leave and a second in a row leaves.
                    if cleared_text.load(Ordering::Relaxed) {
                        idle_interrupt = false;
                        continue;
                    }
                    if idle_interrupt {
                        break;
                    }
                    idle_interrupt = true;
                    self.ui.info("(press Ctrl-C again, or Ctrl-D, to quit)");
                    continue;
                }
                Err(ReadlineError::Eof) => break,
                Err(e) => return Err(e.into()),
            };
            idle_interrupt = false;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // `/login` is kept out: its argument may be a key pasted too early.
            if login::command_arg(line, "/login").is_none() {
                let _ = ed.add_history_entry(line);
            }
            match line {
                "/exit" | "/quit" | "/q" => break,
                "/help" | "/?" => self.ui.info(HELP),
                "/reset" => {
                    engine.reset()?;
                    self.until(events, |k| matches!(k, EventKind::HistoryReset))
                        .await;
                }
                "/compact" => {
                    engine.compact()?;
                    self.until(events, |k| {
                        matches!(k, EventKind::Compacted { .. } | EventKind::Error { .. })
                    })
                    .await;
                }
                "/cost" => {
                    let s = self.usage.summary();
                    self.ui.info(&s);
                    if let Some(c) = self.context {
                        self.ui.info(&format!(
                            "context: {} of {} tokens ({}%)",
                            crate::cost::human(c.used),
                            crate::cost::human(c.window),
                            c.percent()
                        ));
                    }
                }
                "/ports" => match &self.sandbox {
                    None => self.ui.info("the sandbox is still starting"),
                    Some(s) if s.ports.is_empty() => {
                        self.ui.info("no published ports (use --port)");
                    }
                    Some(s) => {
                        for (guest, host) in s.ports.clone() {
                            self.ui.info(&format!("{host} → {guest}  (http://{host})"));
                        }
                    }
                },
                "/usage" => self.plan_usage().await,
                cmd if login::command_arg(cmd, "/login").is_some() => {
                    let arg = login::command_arg(cmd, "/login").flatten();
                    self.login(&mut ed, arg).await;
                }
                cmd if login::command_arg(cmd, "/logout").is_some() => {
                    let arg = login::command_arg(cmd, "/logout").flatten();
                    self.logout(&mut ed, arg).await;
                }
                cmd if login::command_arg(cmd, "/model").is_some() => {
                    let arg = login::command_arg(cmd, "/model").flatten();
                    self.pick_model(&mut ed, arg).await;
                }
                cmd if cmd.starts_with('/') => {
                    self.ui.info(&format!("unknown command {cmd}; /help"));
                }
                task => {
                    if let TurnOutcome::SandboxLost(_) =
                        self.turn(engine, events, task, intr).await?
                    {
                        break;
                    }
                }
            }
        }
        let _ = ed.save_history(history);
        Ok(())
    }

    /// `/login [provider]`: save a checked key. For the provider of this session, the
    /// session uses it from the next request on; another provider becomes the default of
    /// the next start (a conversation cannot move between providers).
    async fn login(&mut self, ed: &mut rustyline::DefaultEditor, arg: Option<&str>) {
        let Some(mut acc) = self.account.clone() else {
            self.ui.info(NO_ACCOUNT);
            return;
        };
        let mut p = login::TermPrompter { ed };
        let base = |x| acc.base_url(x);
        let done = match login::login(&mut p, &acc.store, acc.catalog.as_ref(), &base, arg).await {
            Ok(Some(done)) => done,
            Ok(None) => return,
            Err(e) => {
                self.ui.line(&format!("error: {e:#}"));
                return;
            }
        };
        if done.provider != acc.resolved.provider {
            self.ui.info(&format!(
                "this session stays on {}: a conversation cannot move to another provider. \
                 {} is used from the next start",
                acc.resolved.provider.name(),
                done.provider.name()
            ));
            return;
        }
        let Some(key) = done.key else {
            // The ChatGPT sign-in: its token source reads the file on every request.
            self.ui
                .info("this session uses the new sign-in from the next request on");
            return;
        };
        let mut r = acc.resolved.clone();
        r.key = Some(key);
        r.key_saved = true;
        r.model = acc.switch.model().to_owned();
        match provider::build_client(&r, &acc.options) {
            Ok(client) => {
                acc.switch.switch(client);
                acc.resolved = r;
                self.account = Some(acc);
                self.ui
                    .info("this session uses the new key from the next request on");
            }
            Err(e) => self.ui.line(&format!(
                "warning: the new key is saved, but this session keeps the old one: {e}"
            )),
        }
    }

    /// `/usage`: the plan's usage meters (OpenCode Go); other providers have none.
    async fn plan_usage(&mut self) {
        let Some(acc) = self.account.clone() else {
            self.ui.info(NO_ACCOUNT);
            return;
        };
        let r = &acc.resolved;
        match login::usage_report(
            "/usage",
            acc.catalog.as_ref(),
            r.provider,
            &r.base_url,
            r.key.as_ref(),
        )
        .await
        {
            Ok(text) => self.ui.info(&text),
            Err(e) => self.ui.line(&e),
        }
    }

    /// `/logout [provider]`: remove a saved key, or revoke the ChatGPT sign-in.
    async fn logout(&mut self, ed: &mut rustyline::DefaultEditor, arg: Option<&str>) {
        let Some(acc) = &self.account else {
            self.ui.info(NO_ACCOUNT);
            return;
        };
        let mut p = login::TermPrompter { ed };
        let issuer = crate::llm::siwc::Issuer::openai();
        match login::logout(&mut p, &acc.store, &issuer, arg).await {
            Ok(Some(provider::ProviderArg::Chatgpt))
                if acc.resolved.provider == provider::ProviderArg::Chatgpt =>
            {
                self.ui.info(
                    "this session has no ChatGPT sign-in any more: its next request needs \
                     /login chatgpt",
                );
            }
            Ok(Some(gone)) if gone == acc.resolved.provider && acc.resolved.key_saved => {
                self.ui
                    .info("this session keeps the key it holds until it ends");
            }
            Ok(_) => {}
            Err(e) => self.ui.line(&format!("error: {e:#}")),
        }
    }

    /// `/model [text]`: pick a model from the provider's list; used from the next request
    /// on and saved as the provider's default model.
    async fn pick_model(&mut self, ed: &mut rustyline::DefaultEditor, arg: Option<&str>) {
        let Some(mut acc) = self.account.clone() else {
            self.ui.info(NO_ACCOUNT);
            return;
        };
        let r = acc.resolved.clone();
        let credential = match login::list_credential(&r).await {
            Ok(c) => c,
            Err(e) => {
                self.ui
                    .line(&format!("error: the model list could not be read: {e}"));
                return;
            }
        };
        let mut p = login::TermPrompter { ed };
        let current = acc.switch.model().to_owned();
        let Some(id) = login::pick_model(
            &mut p,
            acc.catalog.as_ref(),
            r.provider,
            &r.base_url,
            credential.as_ref(),
            &current,
            arg,
        )
        .await
        else {
            return;
        };
        let mut next = r.clone();
        next.model.clone_from(&id);
        let client = match provider::build_client(&next, &acc.options) {
            Ok(c) => c,
            Err(e) => {
                self.ui.line(&format!("error: {e}"));
                return;
            }
        };
        acc.switch.switch(client);
        acc.resolved = next;
        let saved = acc.store.update(|s| {
            s.models.insert(r.provider.name().to_owned(), id.clone());
        });
        self.account = Some(acc);
        self.model.clone_from(&id);
        match saved {
            Ok(_) => self.ui.info(&format!(
                "model {id} from the next request on; saved as the default model of {}",
                r.provider.name()
            )),
            Err(e) => self.ui.line(&format!(
                "model {id} from the next request on; not saved: {e:#}"
            )),
        }
    }
}

const NO_ACCOUNT: &str = "not available here: /login, /logout, /model and /usage belong to the \
                          crab command line";

/// Look for skills in the mounted host directories and in the user's skills directory,
/// and stage the user's directory when it has skills.
///
/// The roots are this front end's decision ([`SkillScope`]): nothing else is scanned.
fn find_skills(
    ws: &WorkspaceClient,
    opts: &SessionOptions,
    state_root: &Path,
    mounts: &[WorkspaceMount],
    ui: &mut Ui,
) -> (Skills, Option<WorkspaceMount>) {
    let mut scope = SkillScope::new(
        opts.host_mounts
            .iter()
            .map(|h| SkillRoot {
                host: h.host.clone(),
                guest: h.guest.display().to_string(),
                layout: Layout::DotAgents,
            })
            .collect(),
    );
    let user_dir = skills::user_dir(state_root);
    let guest = PathBuf::from(skills::USER_GUEST);
    let taken = mounts
        .iter()
        .any(|m| m.guest_path.starts_with(&guest) || guest.starts_with(&m.guest_path));
    if taken {
        // Not an error: the directory is just not offered.
        if user_dir.is_dir() {
            ui.line(&format!(
                "warning: {} is not offered: a mount covers {}",
                user_dir.display(),
                skills::USER_GUEST
            ));
        }
    } else {
        scope.roots.push(SkillRoot {
            host: user_dir.clone(),
            guest: skills::USER_GUEST.to_owned(),
            layout: Layout::Flat,
        });
    }
    let catalog = FileSkillSource.discover(&scope);
    for s in &catalog.diagnostics {
        ui.line(&format!("warning: skill not loaded: {s}"));
    }
    if !catalog.entries.iter().any(is_user_skill) {
        return (catalog.index(), None);
    }
    let staged = UserSkillsStager {
        ws,
        user_dir: &user_dir,
    }
    .stage(&catalog);
    for s in &staged.diagnostics {
        ui.line(&format!("warning: {s}"));
    }
    let mount = staged.mount.map(|m| WorkspaceMount {
        workspace: WorkspaceRef::parse(&m.workspace),
        guest_path: PathBuf::from(m.guest_path),
        mode: MountMode::ReadOnly,
        sync: None,
    });
    (staged.catalog.index(), mount)
}

/// Is `entry` read at the CLI user's skills directory?
fn is_user_skill(entry: &SkillEntry) -> bool {
    user_relative(entry).is_some()
}

/// The path of `entry` below [`skills::USER_GUEST`], when it is read there.
fn user_relative(entry: &SkillEntry) -> Option<&str> {
    entry
        .guest_path
        .strip_prefix(skills::USER_GUEST)?
        .strip_prefix('/')
}

/// The CLI's staging of the user's skills: a managed read-only workspace, named by the
/// digest of its content, mounted at [`skills::USER_GUEST`].
struct UserSkillsStager<'a> {
    ws: &'a WorkspaceClient,
    user_dir: &'a Path,
}

impl SkillStager for UserSkillsStager<'_> {
    fn stage(&self, catalog: &SkillCatalog) -> StagedSkills {
        let (workspace, snap) = match user_skills_mount(self.ws, self.user_dir) {
            Ok(staged) => staged,
            Err(e) => {
                let mut kept = catalog.clone();
                kept.entries.retain(|k| !is_user_skill(k));
                return StagedSkills {
                    catalog: kept,
                    mount: None,
                    diagnostics: vec![format!(
                        "skills in {} are not offered: {e:#}",
                        self.user_dir.display()
                    )],
                };
            }
        };
        let mut staged = catalog.clone();
        // The index names only what the model can read: a skill whose file was left out
        // of the copy (limits) or changed since it was found (another revision) is not
        // listed. The staged workspace is named by the digest of the same content.
        staged.entries.retain(|k| {
            if !is_user_skill(k) {
                return true;
            }
            let Some(rel) = user_relative(k) else {
                return false;
            };
            snap.files
                .iter()
                .any(|(p, bytes)| p == rel && skills::revision_of(bytes) == k.revision)
        });
        StagedSkills {
            catalog: staged,
            mount: Some(StagedMount {
                workspace,
                guest_path: skills::USER_GUEST.to_owned(),
            }),
            diagnostics: snap
                .skipped
                .iter()
                .map(|s| format!("skill file not copied: {s}"))
                .collect(),
        }
    }
}

/// Prefix of the managed workspaces that hold a copy of the user's skills.
const SKILLS_WORKSPACE: &str = "skills-";
/// Written last: a workspace without it is not finished.
const SKILLS_DONE: &str = ".sandcrab-complete";

/// A managed workspace with a copy of the user's skills directory, named by its content.
///
/// A copy, not the directory itself: `<state root>/agent/skills` lies inside the state root,
/// which holds the keys and every workspace, and a registered host directory may not overlap
/// it. The copy is never changed once finished (a running sandbox that has it mounted never
/// sees a file change), a changed directory makes a new one, and the ones that are no longer
/// current are removed when nothing has them mounted.
fn user_skills_mount(
    ws: &WorkspaceClient,
    user_dir: &Path,
) -> anyhow::Result<(String, skills::Snapshot)> {
    let snap =
        skills::snapshot(user_dir).with_context(|| format!("reading {}", user_dir.display()))?;
    let name = format!("{SKILLS_WORKSPACE}{}", snap.digest());
    let done = ws
        .read_file(WorkspaceRef::parse(&name), SKILLS_DONE)
        .is_ok();
    if !done {
        ensure_workspace(ws, &name)?;
        for (path, bytes) in &snap.files {
            ws.put_file(WorkspaceRef::parse(&name), path, bytes)?;
        }
    }
    // Written again on every use: it is what keeps the copy from looking unused (below).
    ws.put_file(WorkspaceRef::parse(&name), SKILLS_DONE, b"")?;
    // Earlier copies: removed when no sandbox holds them (the registry refuses otherwise).
    // A session that chose one a moment ago may not have mounted it yet: only the ones left
    // alone for ten minutes go.
    let stale = chrono::Utc::now() - chrono::Duration::minutes(10);
    for old in ws.list()?.into_iter().filter(|w| {
        w.name.starts_with(SKILLS_WORKSPACE)
            && w.name != name
            && matches!(w.backing, WorkspaceBacking::ManagedDir(_))
            && w.updated_at < stale
    }) {
        let _ = ws.remove(WorkspaceRef::parse(&old.name), true); // ignore: still mounted elsewhere
    }
    Ok((name, snap))
}

/// What `run_session` worked out before the engine starts.
struct Start {
    cwd: Option<String>,
    cache_dir: Option<String>,
    state_root: PathBuf,
    /// The session store's directory.
    sessions: PathBuf,
    spec: SessionSpec,
    /// Project instruction files, rendered.
    preamble: Option<String>,
    /// The skills found on the host (none when the host owns them).
    skills: Skills,
    /// The stored session to continue and its (locked) journal.
    resumed: Option<(LoadedSession, SessionStorage)>,
}

async fn drive(
    mut front: Front,
    exec: Arc<SandboxExecutor>,
    llm: Arc<dyn LlmClient>,
    opts: &SessionOptions,
    start: Start,
    intr: &Interrupt,
) -> anyhow::Result<SessionReport> {
    let Start {
        cwd,
        cache_dir,
        state_root,
        sessions,
        spec,
        preamble,
        skills,
        resumed,
    } = start;
    // The system prompt is fixed for the session, so it is written before the first
    // request. It names the published host ports, which exist only once the sandbox is up:
    // with --port (or a working directory that cannot be told in advance) wait for it.
    let up = if opts.ports.is_empty() && cwd.is_some() {
        None
    } else {
        Some(
            exec.ready()
                .await
                .map_err(|m| spawn_error(&opts.template, &m))?,
        )
    };
    let (cwd, ports) = match up {
        Some(info) => (info.cwd, info.ports),
        None => (cwd.unwrap_or_default(), Vec::new()),
    };

    let one_shot = opts.prompt.is_some();
    let defs = sandcrab_sdk::tool_definitions();
    let (catalog, direct) =
        crate::catalog::ToolCatalog::build(anthropic_tools(&defs), &Default::default());
    let system = system_prompt(&PromptContext {
        template: opts.template.clone(),
        cwd: cwd.clone(),
        mounts: front.infos.clone(),
        network: front.network.clone(),
        ports: ports.clone(),
        mcp_servers: Vec::new(),
        tools: direct
            .iter()
            .filter_map(|d| d["name"].as_str().map(str::to_owned))
            .collect(),
        one_shot,
        keep_alive_secs: opts.keep_alive_secs,
        cache_dir,
        host_owned: opts.host_owned,
    });
    // The session store: the journal of the session being resumed, or a new one (its file
    // appears with the first finished turn).
    let (session, storage, seed) = match resumed {
        Some((loaded, mut storage)) => {
            if loaded.spec != spec {
                // Other mounts (or template, ...) than last time: the journal says so, and
                // `--continue` finds the session under them from now on.
                let record = Record::Spec {
                    ts: store::now_ts(),
                    spec,
                };
                if let Err(e) = storage.journal_mut().append(&record) {
                    front.ui.line(&format!("warning: {e}"));
                }
            }
            (loaded.header.id.clone(), Some(storage), Some(loaded))
        }
        None if opts.host_owned.sessions => (store::new_session_id(), None, None),
        None => {
            let id = store::new_session_id();
            let provider = llm.provider();
            let header = SessionHeader::new(&id, llm.model(), &system, spec)
                .with_provider(&provider.name, &provider.base_url);
            let storage =
                SessionStorage::create(Arc::new(FileSessionStore::new(sessions.clone())), header)?;
            (id, Some(storage), None)
        }
    };
    front.session.clone_from(&session);
    front.journal = storage
        .as_ref()
        .map(|_| store::journal_path(&sessions, &session));

    let mut cfg = EngineConfig::new(llm, exec, system, direct);
    cfg.deferred = Some(Arc::new(catalog));
    cfg.session_id = session;
    cfg.max_turns = opts.max_turns.max(1);
    cfg.context = opts.limits.context.clone();
    cfg.budget = opts.limits.budget.clone();
    cfg.store = storage;
    cfg.context.compaction_disabled = opts.host_owned.compaction;
    cfg.preamble = preamble.into_iter().chain(skills.render()).collect();
    cfg.process_start = opts.process_start;
    if let Some(loaded) = seed {
        // The index the journal holds stays as it is; what changed since comes as a note.
        cfg.prompt_notes = std::iter::once(RESUME_NOTE.to_owned())
            .chain(
                (!opts.host_owned.skills)
                    .then(|| skills.update_since(&loaded.messages))
                    .flatten(),
            )
            .collect();
        cfg.history = loaded.messages;
        cfg.usage = loaded.totals;
        cfg.turns = loaded.turns;
    }
    let (engine, mut events) = engine::start(cfg);

    let result = async {
        if intr.count() > 0 {
            return Ok((130, Some(TurnOutcome::Interrupted)));
        }
        let Some(prompt) = &opts.prompt else {
            front
                .repl(
                    &engine,
                    &mut events,
                    intr,
                    &state_root.join("crabagent_history"),
                    opts.process_start,
                )
                .await?;
            return Ok((0, None));
        };
        let out = front.turn(&engine, &mut events, prompt, intr).await?;
        let code = match out {
            TurnOutcome::Done => 0,
            TurnOutcome::Interrupted => 130,
            _ => 1,
        };
        if opts.keep_alive_secs > 0
            && !matches!(out, TurnOutcome::Interrupted | TurnOutcome::SandboxLost(_))
        {
            front.hold(opts.keep_alive_secs, intr).await;
        }
        anyhow::Ok((code, Some(out)))
    }
    .await;

    let usage_summary = front.usage.summary();
    if result.is_ok() {
        front.ui.info(&format!("usage: {usage_summary}"));
    }
    // Teardown (always): the engine destroys its sandbox, waiting for a spawn that is still
    // under way. The caller's `Sandcrab::shutdown` is the final safety net.
    let _ = engine.close();
    front
        .until(&mut events, |k| matches!(k, EventKind::Closed { .. }))
        .await;

    // The journal exists once a turn has finished: only then is there something to resume.
    let journal = front.journal.take().filter(|p| p.is_file());
    if journal.is_some() {
        front.ui.info(&format!(
            "session {0} saved (continue it with --resume {0}, or --continue)",
            front.session
        ));
    }

    let (exit_code, outcome) = result?;
    Ok(SessionReport {
        exit_code,
        outcome,
        session_id: front.session.clone(),
        journal,
        usage_summary,
        sandbox_id: front
            .sandbox
            .as_ref()
            .map(|s| s.id.clone())
            .or(front.destroyed.clone())
            .unwrap_or_default(),
    })
}

/// The workspace cache dir (`<cwd>/.cache`) when the cwd is a read-write mount of a
/// Sandcrab-managed workspace (`ManagedDir`). A `HostDir` workspace is the user's own
/// directory (often a git repo): caches are not redirected there.
#[must_use]
pub fn workspace_cache_dir(
    ws: &WorkspaceClient,
    mounts: &[WorkspaceMount],
    cwd: Option<&str>,
) -> Option<String> {
    let cwd = cwd?;
    let m = mounts
        .iter()
        .find(|m| m.mode == MountMode::ReadWrite && m.guest_path == Path::new(cwd))?;
    let managed = ws
        .get(m.workspace.clone())
        .is_ok_and(|w| matches!(w.backing, WorkspaceBacking::ManagedDir(_)));
    managed.then(|| format!("{}/.cache", cwd.trim_end_matches('/')))
}

/// Env pointing package / browser caches at `dir`. Playwright (Linux) and pip / uv follow
/// `XDG_CACHE_HOME`; npm needs its own variable. Templates that set an explicit path in
/// the image (the `render` template's `PLAYWRIGHT_BROWSERS_PATH`) keep it.
#[must_use]
pub fn cache_env(dir: &str) -> [(String, String); 2] {
    [
        ("XDG_CACHE_HOME".into(), dir.to_owned()),
        ("npm_config_cache".into(), format!("{dir}/npm")),
    ]
}

const HELP: &str = "/exit  quit (destroys the sandbox; the workspace persists)\n\
                    /reset  forget the conversation (same sandbox)\n\
                    /compact  replace the older part of the conversation by a summary\n\
                    /ports  published ports\n\
                    /cost   token usage, cost and context window so far\n\
                    /usage  the plan's usage meters (OpenCode Go)\n\
                    /login [provider]  save an API key (checked first; mode 0600)\n\
                    /logout [provider]  remove a saved key\n\
                    /model [text]  pick the model from the provider's list\n\
                    Ctrl-C during a turn interrupts it; at an empty prompt, twice quits (Ctrl-D too).";

/// `--crabd`, else `$SANDCRAB_CRABD`, else the `crabd` next to this program (its links
/// resolved: a release ships the two side by side, and `install.sh` links only `crab`
/// into a bin directory), else `<target dir>/<arch>-unknown-linux-musl/release/crabd`
/// (target dir: `$CARGO_TARGET_DIR`, else `target/`).
#[must_use]
pub fn crabd_path(cli: &Cli) -> PathBuf {
    let exe = std::env::current_exe().ok();
    resolve_crabd(
        cli.crabd.as_deref(),
        std::env::var_os("SANDCRAB_CRABD"),
        exe.as_deref(),
    )
}

/// [`crabd_path`] with its inputs given: the flag, the variable, the program's own path.
fn resolve_crabd(
    flag: Option<&Path>,
    var: Option<std::ffi::OsString>,
    exe: Option<&Path>,
) -> PathBuf {
    if let Some(p) = flag {
        return p.to_owned();
    }
    if let Some(v) = var.filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    exe.and_then(|e| std::fs::canonicalize(e).ok())
        .and_then(|e| Some(e.parent()?.join("crabd")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| sandcrab_sdk::core::crabd_build_path(Path::new("")))
}

/// microVM backends inject `crabd` into the template rootfs: fail fast, with the fix.
#[cfg(any(
    all(feature = "firecracker", target_os = "linux"),
    all(
        feature = "libkrun",
        any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
    )
))]
fn require_crabd(backend: crate::cli::BackendArg, crabd: &Path) -> anyhow::Result<()> {
    if !crabd.is_file() {
        bail!(
            "{} backend unavailable: static crabd {} not found (build it with \
             scripts/build-crabd.sh, or pass --crabd / SANDCRAB_CRABD)",
            backend.name(),
            crabd.display()
        );
    }
    Ok(())
}

/// Build a [`Sandcrab`] on the explicitly selected backend. Never falls back: a backend
/// whose prerequisites are missing is an error naming them.
pub fn build_sandcrab(cli: &Cli) -> anyhow::Result<Sandcrab> {
    build_sandcrab_with(cli, None, None)
}

/// [`build_sandcrab`], with the policy that allows ad-hoc host mounts
/// (`SandboxConfig::host_mount`); without one every such mount is refused.
///
/// `docker_stop_grace`: how long a Docker sandbox gets between SIGTERM and SIGKILL when it
/// is destroyed, instead of the backend's default. Zero removes it at once.
#[cfg_attr(not(feature = "docker"), allow(unused_variables))]
#[cfg_attr(
    not(any(
        feature = "docker",
        all(feature = "firecracker", target_os = "linux"),
        all(
            feature = "libkrun",
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        )
    )),
    allow(unreachable_code, unused_imports)
)]
pub fn build_sandcrab_with(
    cli: &Cli,
    mount_policy: Option<sandcrab_sdk::MountPolicy>,
    docker_stop_grace: Option<std::time::Duration>,
) -> anyhow::Result<Sandcrab> {
    use crate::cli::BackendArg;

    let env = std::env::var(DEPRECATED_INSECURE_ENV).ok();
    if deprecated_opt_in_used(cli.allow_insecure, env.as_deref()) {
        eprintln!("{DEPRECATED_INSECURE_WARNING}");
    }
    let Some(backend) = cli.backend else {
        bail!(
            "no backend selected: pass --backend <{}> (or set SANDCRAB_BACKEND); crab \
             never picks one",
            crate::cli::compiled_backends()
        );
    };
    let state = match &cli.state_dir {
        Some(d) => d.clone(),
        None => sandcrab_sdk::core::default_state_root()?,
    };
    let mut builder = Sandcrab::builder().state_dir(&state);
    if let Some(policy) = mount_policy {
        builder = builder.mount_policy(policy);
    }
    let dirs = if cli.templates_dirs.is_empty() {
        [PathBuf::from("templates"), state.join("templates")]
            .into_iter()
            .filter(|d| d.is_dir())
            .collect()
    } else {
        cli.templates_dirs.clone()
    };
    for d in dirs {
        builder = builder.templates_dir(d);
    }
    match backend {
        #[cfg(feature = "docker")]
        BackendArg::Docker => {
            let mut config = sandcrab_sdk::DockerConfig {
                crabd_path: crabd_path(cli),
                ..sandcrab_sdk::DockerConfig::default()
            };
            if let Some(grace) = docker_stop_grace {
                config.limits.stop_grace = grace;
            }
            builder = builder.docker(config);
        }
        #[cfg(all(feature = "firecracker", target_os = "linux"))]
        BackendArg::Firecracker => {
            // Hardware isolated; the backend checks /dev/kvm and the pinned kernel /
            // firecracker binary itself (same config as `sandcrab --backend firecracker`).
            let crabd = crabd_path(cli);
            require_crabd(backend, &crabd)?;
            builder =
                builder.firecracker(sandcrab_sdk::FirecrackerConfig::with_home(&state, crabd));
        }
        #[cfg(all(
            feature = "libkrun",
            any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
        ))]
        BackendArg::Libkrun => {
            // Hardware isolated. Same config as `sandcrab --backend libkrun`: signed helper in
            // <root>/bin, pinned libkrun from <root>/artifacts/libkrun/<version>/, the pinned
            // userspace netstack for `unrestricted` (never TSI: the deprecated TSI opt-in is
            // not offered here), host-dir workspaces shared live over virtio-fs.
            let home = std::path::absolute(&state)
                .with_context(|| format!("resolving {}", state.display()))?;
            let crabd = std::path::absolute(crabd_path(cli))?;
            require_crabd(backend, &crabd)?;
            let mut c = sandcrab_sdk::LibkrunConfig::with_home(&home, crabd);
            c.lib_dir = Some(sandcrab_sdk::libkrun::artifacts::default_dir(&home));
            c.cgroup_parent = sandcrab_sdk::libkrun::config::cgroup_parent_from_env();
            builder = builder.libkrun(c);
        }
    }
    builder.build().with_context(|| {
        format!(
            "cannot initialise the {0} backend; crab never falls back to another backend \
             (`sandcrab doctor --backend {0}` lists its prerequisites)",
            backend.name()
        )
    })
}

/// How long the Docker daemon has to answer the readiness check.
#[cfg(feature = "docker")]
const DOCKER_PING_TIMEOUT: Duration = Duration::from_secs(10);

/// Build the backend of a command-line run and check that it can start a sandbox: the
/// backend's own checks (the microVM backends verify their helper, libraries and `crabd`
/// as they are built), and for Docker an answer from the daemon. A backend that is not
/// ready ends the run with the reason; there is never a fallback to another one.
pub async fn ready_sandcrab(
    cli: &Cli,
    backend: crate::cli::BackendArg,
    source: crate::cli::BackendSource,
) -> anyhow::Result<Sandcrab> {
    ready_sandcrab_with(cli, backend, source, None, None).await
}

pub(crate) async fn ready_sandcrab_with(
    cli: &Cli,
    backend: crate::cli::BackendArg,
    source: crate::cli::BackendSource,
    policy: Option<sandcrab_sdk::MountPolicy>,
    stop_grace: Option<Duration>,
) -> anyhow::Result<Sandcrab> {
    let name = backend.name();
    let not_ready = |why: String| {
        anyhow::anyhow!(
            "backend {name} ({}) is not ready: {why}\ncrab never falls back to another \
             backend: fix it (`sandcrab doctor --backend {name}` lists what it needs) or \
             choose another with --backend <{}>",
            source.describe(),
            crate::cli::compiled_backends()
        )
    };
    let mut cli = cli.clone();
    cli.backend = Some(backend);
    // The cause only: the context of `build_sandcrab` repeats what `not_ready` says.
    let sc = build_sandcrab_with(&cli, policy, stop_grace)
        .map_err(|e| not_ready(e.root_cause().to_string()))?;
    #[cfg(feature = "docker")]
    if let Some(d) = sc.docker_backend() {
        match tokio::time::timeout(DOCKER_PING_TIMEOUT, d.ping()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(not_ready(e.to_string())),
            Err(_) => {
                return Err(not_ready(format!(
                    "the Docker daemon did not answer within {DOCKER_PING_TIMEOUT:?}"
                )));
            }
        }
    }
    Ok(sc)
}

/// The state root: `--state-dir` / `$SANDCRAB_HOME`, else `~/.sandcrab`.
pub fn state_root(cli: &Cli) -> anyhow::Result<PathBuf> {
    match &cli.state_dir {
        Some(d) => Ok(d.clone()),
        None => Ok(sandcrab_sdk::core::default_state_root()?),
    }
}

/// `crab config`: show the saved defaults, or change one. Returns what to print.
pub fn config_command(
    store: &crate::settings::SettingsStore,
    args: &crate::cli::ConfigArgs,
) -> anyhow::Result<String> {
    use crate::cli::{ConfigAction, ConfigKey};
    match &args.action {
        None => {}
        Some(ConfigAction::Set {
            key: ConfigKey::Backend,
            value,
        }) => {
            let b = crate::cli::parse_backend(value).map_err(anyhow::Error::msg)?;
            store.update(|s| s.backend = Some(b.name().to_owned()))?;
            return Ok(format!("default backend: {}\n", b.name()));
        }
        Some(ConfigAction::Set {
            key: ConfigKey::Provider,
            value,
        }) => {
            let p = provider::parse_provider(value).map_err(anyhow::Error::msg)?;
            store.update(|s| s.provider = Some(p.name().to_owned()))?;
            return Ok(format!("default provider: {}\n", p.name()));
        }
        Some(ConfigAction::Set {
            key: ConfigKey::HostOwned,
            value,
        }) => {
            let names = crate::host_mode::HostOwned::parse_startup_names(value.split(','))?.names();
            store.update(|s| s.host_owned = Some(names.iter().map(|n| n.to_string()).collect()))?;
            return Ok(format!("host-owned: {}\n", names.join(",")));
        }
        Some(ConfigAction::Unset { key }) => {
            store.update(|s| match key {
                ConfigKey::HostOwned => s.host_owned = None,
                ConfigKey::Backend => s.backend = None,
                ConfigKey::Provider => s.provider = None,
            })?;
            return Ok(format!(
                "default {} removed\n",
                match key {
                    ConfigKey::HostOwned => "host-owned",
                    ConfigKey::Backend => "backend",
                    ConfigKey::Provider => "provider",
                }
            ));
        }
    }
    let s = store.load()?;
    let keys = store.saved_key_providers()?;
    let unset = "(not set)";
    let mut out = format!("{}\n", store.settings_path().display());
    out.push_str(&format!(
        "  backend   {}\n",
        s.backend.as_deref().unwrap_or(unset)
    ));
    out.push_str(&format!(
        "  provider  {}\n",
        s.provider.as_deref().unwrap_or(unset)
    ));
    if let Some(names) = s.host_owned {
        out.push_str(&format!("  host-owned  {}\n", names.join(",")));
    }
    for (p, m) in &s.models {
        out.push_str(&format!("  model     {m} ({p})\n"));
    }
    out.push_str(&format!(
        "{}\n  keys saved for: {}\n",
        store.credentials_path().display(),
        if keys.is_empty() {
            "none (/login saves one)".to_owned()
        } else {
            keys.join(", ")
        }
    ));
    Ok(out)
}

/// The session's backend line: what the backend does and does not isolate, from its declared
/// [`BackendCapabilities`]. Prefixed with `warning:` when the sandbox is not hardware isolated
/// or the template's `disk_mb` is not enforced.
#[must_use]
pub fn backend_line(kind: &str, caps: BackendCapabilities, disk_enforced: bool) -> String {
    let mut parts = vec![
        if caps.hardware_isolated {
            "hardware isolated (microVM)"
        } else {
            "not hardware isolated (shared host kernel)"
        },
        if caps.multi_tenant_safe {
            "multi-tenant safe"
        } else {
            "not multi-tenant safe"
        },
        if caps.supports_host_dir_mounts {
            "live host-dir mounts"
        } else {
            "workspaces copied in at spawn and synced back at exit (no live host-dir sharing)"
        },
    ];
    if !disk_enforced {
        parts.push("template disk_mb is not enforced");
    }
    let warn = if !caps.hardware_isolated || !disk_enforced {
        "warning: "
    } else {
        ""
    };
    format!("{warn}backend `{kind}`: {}", parts.join(", "))
}

/// Does the backend enforce the template's `disk_mb`? (Docker reports it; the microVM
/// backends size their disks from it.) Same rule as the `sandcrab` CLI.
pub(crate) fn enforces_disk_limit(sc: &Sandcrab) -> bool {
    #[cfg(feature = "docker")]
    if let Some(d) = sc.docker_backend() {
        return d.enforces_disk_limit();
    }
    let _ = sc;
    true
}

fn default_ssh_host(dot: &DotEnv) -> Option<String> {
    if let Some(h) = dot.lookup(SSH_HOST_ENV) {
        return Some(h);
    }
    let user = std::env::var("USER").ok()?;
    let host = std::fs::read_to_string("/etc/hostname").ok()?;
    let host = host.trim();
    (!host.is_empty()).then(|| format!("{user}@{host}"))
}

/// From a terminating signal to the exit of the process: the sandbox is destroyed within
/// this, or the process says that it could not and exits anyway.
pub const TERMINATE_BOUND: Duration = Duration::from_secs(8);
/// At a normal exit: how long the last cleanup may take (the engine's own close is bounded
/// separately, see [`crate::engine::DEFAULT_CLOSE_WAIT`]).
pub const EXIT_CLEANUP_BOUND: Duration = Duration::from_secs(8);

/// `--context-report`: the fixed prefix of an `acp --host-sandbox` session in the current
/// directory.
fn context_report(owned: crate::host_mode::HostOwned) -> anyhow::Result<String> {
    let cwd = std::env::current_dir().context("the current directory")?;
    let dirs = crate::acp::server::plan_dirs(&cwd.to_string_lossy(), &[], &[])
        .map_err(|e| anyhow::anyhow!("the current directory: {}", e.message))?;
    let prefix = crate::acp::prefix::host_owned_prefix(
        owned.union(crate::host_mode::HostOwned::HOST_SANDBOX),
        &dirs,
        &[],
    );
    Ok(crate::acp::prefix::report(
        &prefix,
        &dirs.cwd.display().to_string(),
    ))
}

/// `crab login [provider]`: the same as `/login`, before any session. Exit 1 when nothing
/// was saved.
async fn login_command(
    store: &crate::settings::SettingsStore,
    args: &crate::cli::LoginArgs,
) -> anyhow::Result<u8> {
    let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
    let mut p = login::TermPrompter { ed: &mut ed };
    // `--no-browser` holds for `chatgpt` named here and picked from the list alike.
    let catalog = login::HttpCatalog::new()?;
    let base = |x: provider::ProviderArg| x.default_base_url().unwrap_or_default().to_owned();
    let done = login::login_with_browser(
        &mut p,
        store,
        &catalog,
        &base,
        args.provider.as_deref(),
        !args.no_browser,
    )
    .await?;
    Ok(u8::from(done.is_none()))
}

/// The `crab` command. `started` is when the process began (for the start-up marks).
pub async fn main(mut cli: Cli, started: Instant) -> anyhow::Result<u8> {
    if cli.context_report {
        anyhow::ensure!(
            cli.command.is_none(),
            "--context-report takes no subcommand: it prints the report and exits"
        );
        print!("{}", context_report(cli.startup_owned(None)?)?);
        return Ok(0);
    }
    if let Some(Command::Serve(args)) = &cli.command {
        return crate::serve::http::run(&cli, args).await;
    }
    if let Some(Command::Acp(args)) = &cli.command {
        let args = args.clone();
        return crate::acp::main(cli, args, started).await;
    }
    if let Some(Command::ReapOnExit(args)) = &cli.command {
        // Normally handled before the runtime starts (`main.rs`).
        let (cli, args) = (cli.clone(), args.clone());
        let code = tokio::task::spawn_blocking(move || crate::acp::reaper::run(&cli, &args));
        return Ok(code.await.unwrap_or(1));
    }
    let state = state_root(&cli)?;
    let store = crate::settings::SettingsStore::new(&state);
    if matches!(
        cli.command,
        Some(Command::Sessions(_) | Command::Config(_) | Command::Login(_) | Command::Logout(_))
    ) {
        say_removed_names(None);
    }
    if let Some(Command::Login(args)) = &cli.command {
        return login_command(&store, args).await;
    }
    if let Some(Command::Logout(args)) = &cli.command {
        let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
        let mut p = login::TermPrompter { ed: &mut ed };
        let issuer = crate::llm::siwc::Issuer::openai();
        let gone = login::logout(&mut p, &store, &issuer, args.provider.as_deref()).await?;
        return Ok(u8::from(gone.is_none()));
    }
    if let Some(Command::Sessions(args)) = &cli.command {
        let dir = store::sessions_dir(&state);
        match &args.action {
            None | Some(SessionsAction::List) => {
                let all = store::list(&dir)?;
                if all.is_empty() {
                    println!("no stored sessions in {}", dir.display());
                } else {
                    print!("{}", format_sessions(&all));
                }
            }
            Some(SessionsAction::Title { id, title, .. }) => {
                let summary = FileSessionStore::new(dir.clone()).set_title(id, title.as_deref())?;
                match summary.title {
                    Some(title) => println!("set title for session {id}: {title}"),
                    None => println!("cleared title for session {id}"),
                }
            }
            Some(SessionsAction::Delete { id }) => {
                FileSessionStore::new(dir.clone()).delete(id)?;
                println!("deleted session {id}");
            }
        }
        return Ok(0);
    }
    if let Some(Command::Config(args)) = &cli.command {
        print!("{}", config_command(&store, args)?);
        return Ok(0);
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let dot = DotEnv::load(cli.env_file.as_deref(), &cwd)?;
    say_removed_names(Some(&dot));
    let lookup = |k: &str| dot.lookup(k);
    let mut saved = match store.saved() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("warning: saved settings are not used: {e:#}");
            provider::Saved::default()
        }
    };
    let settings = store.load()?;
    cli.host_owned = cli.host_owned.or(settings.host_owned);
    cli.startup_owned(None)?;
    let backend_saved = settings.backend;
    let settings_file = store.settings_path();
    let catalog: Arc<dyn login::Catalog> = Arc::new(login::HttpCatalog::new()?);
    let interactive = cli.prompt.is_none()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stderr());
    let chatgpt_file = store.chatgpt_path();
    let mut req = cli.provider_request();
    req.saved = Some(&saved);
    req.chatgpt_file = Some(&chatgpt_file);
    let resolved = match provider::resolve_any_model(&req, &lookup) {
        // Provider chatgpt without a sign-in: on a terminal, sign in now.
        Err(e @ provider::ResolveError::NotSignedIn { .. }) if interactive => {
            eprintln!("crab: {e}\nSigning in with ChatGPT now (Ctrl-C stops).");
            let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
            let mut p = login::TermPrompter { ed: &mut ed };
            let issuer = crate::llm::siwc::Issuer::openai();
            if login::login_chatgpt(&mut p, &store, &issuer, true)
                .await?
                .is_none()
            {
                return Err(anyhow::anyhow!("{e}"));
            }
            saved = store.saved()?;
            let mut req = cli.provider_request();
            req.saved = Some(&saved);
            req.chatgpt_file = Some(&chatgpt_file);
            provider::resolve_any_model(&req, &lookup)
        }
        // No key anywhere: on a terminal, /login before the session.
        Err(e @ (provider::ResolveError::NoKey | provider::ResolveError::MissingKey { .. }))
            if interactive =>
        {
            let given = match &e {
                provider::ResolveError::MissingKey { provider, .. }
                    if provider::LOGIN_PROVIDERS.contains(provider)
                        && cli.api_key_env.is_none() =>
                {
                    Some(provider.name())
                }
                provider::ResolveError::MissingKey { .. } => None,
                _ => None,
            };
            let login_here = matches!(e, provider::ResolveError::NoKey) || given.is_some();
            if !login_here {
                return Err(anyhow::anyhow!("{e}"));
            }
            eprintln!("crab: {e}\nSave a key now (/login), or press Enter to stop.");
            let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
            let mut p = login::TermPrompter { ed: &mut ed };
            let base =
                |x: provider::ProviderArg| x.default_base_url().unwrap_or_default().to_owned();
            if login::login(&mut p, &store, catalog.as_ref(), &base, given)
                .await?
                .is_none()
            {
                return Err(anyhow::anyhow!("{e}"));
            }
            saved = store.saved()?;
            let mut req = cli.provider_request();
            req.saved = Some(&saved);
            req.chatgpt_file = Some(&chatgpt_file);
            provider::resolve_any_model(&req, &lookup)
        }
        other => other,
    };
    let mut chosen = resolved.map_err(|e| {
        let hint = match e {
            provider::ResolveError::NoKey | provider::ResolveError::MissingKey { .. } => {
                "; or run crab in a terminal and save a key with /login"
            }
            provider::ResolveError::NotSignedIn { .. } => {
                "; or run crab in a terminal, which signs in"
            }
            provider::ResolveError::Invalid(_) => "",
        };
        match &dot.path {
            Some(p) => anyhow::anyhow!("{e}{hint} (.env: {})", p.display()),
            None => anyhow::anyhow!("{e}{hint}"),
        }
    })?;
    // Before anything is sent with the key, the model list included.
    let process_env = |k: &str| std::env::var(k).ok();
    if let Err(e) = check_env_file_redirect(
        &dot,
        &chosen,
        cli.base_url.is_some(),
        cli.api_key_env.is_some(),
        &process_env,
    ) {
        bail!("{e}");
    }
    if matches!(cli.command, Some(Command::Usage)) {
        let report = login::usage_report(
            "usage",
            catalog.as_ref(),
            chosen.provider,
            &chosen.base_url,
            chosen.key.as_ref(),
        )
        .await;
        return Ok(match report {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        });
    }
    if chosen.model.is_empty() {
        // No default model, and none chosen anywhere. On a terminal the person picks one,
        // as with /model; the pick is saved. Otherwise the same error as ever.
        let no_model = || anyhow::anyhow!("{}", provider::no_default_model(chosen.provider));
        if !interactive {
            return Err(no_model());
        }
        let mut ed = rustyline::DefaultEditor::new().context("starting the line editor")?;
        let mut p = login::TermPrompter { ed: &mut ed };
        match login::choose_start_model(&mut p, catalog.as_ref(), &store, &chosen).await? {
            Some(model) => chosen.model = model,
            None => return Err(no_model()),
        }
    }
    // Anthropic by its own key at its own address is what crab always did; anything
    // else is announced, so that a base URL from a variable or a file is never silent.
    if chosen.inferred
        || chosen.provider_saved
        || chosen.key_saved
        || chosen.provider != provider::ProviderArg::Anthropic
        || Some(chosen.base_url.as_str()) != chosen.provider.default_base_url()
    {
        eprintln!("crab: {}", chosen.notice());
    }
    let mut options = cli.client_options(&lookup);
    // One command-line process is one session: /login and /model rebuild the client, and
    // the provider's session id (OpenCode Go's) stays the same through them.
    options.session_id = Some(uuid::Uuid::new_v4().simple().to_string());
    let switch = Arc::new(crate::acp::llm::SwitchLlm::new(provider::build_client(
        &chosen, &options,
    )?));
    let llm: Arc<dyn LlmClient> = switch.clone();

    let mut opts = SessionOptions::from_cli(&cli)?;
    opts.process_start = Some(started);
    opts.ssh_host = default_ssh_host(&dot);
    opts.account = Some(login::Account {
        store,
        catalog,
        resolved: chosen,
        options,
        switch,
    });
    if opts.prompt.as_deref() == Some("-") {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .context("reading the task from stdin")?;
        opts.prompt = Some(s);
    }

    // The backend: --backend, the saved default, the platform's. Said, then checked: one
    // that is not ready ends the run here, before a sandbox is asked for.
    let (backend, source) = crate::cli::choose_backend(cli.backend, backend_saved.as_deref())
        .map_err(|e| anyhow::anyhow!("{e} ({})", settings_file.display()))?;
    eprintln!("crab: backend {} ({})", backend.name(), source.describe());
    let sc = Arc::new(ready_sandcrab(&cli, backend, source).await?);

    let intr = Interrupt::install();
    let mut task = {
        let sc = sc.clone();
        let intr = intr.clone();
        tokio::spawn(async move { run_session(&sc, llm, opts, &intr).await })
    };
    let joined = tokio::select! {
        j = &mut task => Some(j),
        _ = intr.terminated() => None,
    };
    if let Some(sig) = intr.termination() {
        // SIGTERM / SIGHUP / SIGQUIT: destroy every sandbox, then exit, all within
        // `TERMINATE_BOUND`. The session returns as soon as a spawn in flight has settled
        // (it does not wait for a REPL blocked on a terminal that may be gone).
        eprintln!("crab: received signal {sig}; destroying the sandbox");
        let teardown = async {
            if joined.is_none() {
                let _ = (&mut task).await;
            }
            sc.shutdown().await
        };
        match tokio::time::timeout(TERMINATE_BOUND, teardown).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("warning: sandbox cleanup: {e}"),
            Err(_) => eprintln!(
                "warning: sandbox cleanup not finished after {TERMINATE_BOUND:?}; exiting"
            ),
        }
        std::process::exit(128 + sig);
    }
    let Some(joined) = joined else {
        bail!("the termination signal was lost");
    };
    // Safety net: whatever happened above (error, panic), no sandbox outlives us. The
    // engine has destroyed its own already; this waits for a teardown still under way.
    match tokio::time::timeout(EXIT_CLEANUP_BOUND, sc.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("warning: sandbox cleanup: {e}"),
        Err(_) => {
            eprintln!("warning: sandbox cleanup not finished after {EXIT_CLEANUP_BOUND:?}; exiting")
        }
    }
    match joined {
        Ok(Ok(report)) => Ok(report.exit_code),
        Ok(Err(e)) => Err(e),
        Err(e) => bail!("crab crashed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `codex` session resumed on `chatgpt` loses its `codex` reasoning once; the reasoning
    /// of the turns run on `chatgpt` after that is kept by the next resume.
    #[test]
    fn a_codex_session_moves_to_chatgpt_once() {
        let key = crate::llm::openai_responses::request::REASONING_ITEM_KEY;
        let reply = |reasoning: &str, text: &str| {
            serde_json::json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", key: {"type": "reasoning", "encrypted_content": reasoning}},
                {"type": "text", "text": text},
            ]})
        };
        let step = |base: usize, messages: Vec<serde_json::Value>| {
            Record::Step(store::StepRecord {
                ts: store::now_ts(),
                turn: 1,
                step: 1,
                model: "m".into(),
                base,
                messages: std::borrow::Cow::Owned(messages),
                totals: UsageTotals::default(),
                compaction: None,
                provider: None,
            })
        };
        let dir = tempfile::tempdir().unwrap();
        let root: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().to_path_buf()));
        let header = SessionHeader::new("s1", "m", "sys", store::SessionSpec::default())
            .with_provider("codex", "https://chatgpt.com/backend-api/codex");
        let mut w = SessionStorage::create(Arc::clone(&root), header).unwrap();
        w.journal_mut()
            .append(&step(0, vec![reply("codex-enc", "one")]))
            .unwrap();
        drop(w);
        let chatgpt = ProviderId {
            name: "chatgpt".into(),
            base_url: "https://api.openai.com/v1".into(),
        };

        // First resume: the codex reasoning goes, the move is recorded.
        let mut loaded = root.load("s1").unwrap();
        let mut w = SessionStorage::resume(Arc::clone(&root), "s1", loaded.valid_len).unwrap();
        move_codex_session(&mut loaded, w.journal_mut(), &chatgpt).unwrap();
        assert!(loaded.messages[0]["content"][0].get(key).is_none());
        assert_eq!(loaded.messages[0]["content"][1]["text"], "one");
        assert_eq!(loaded.header.provider, "chatgpt");
        // A turn on chatgpt, with its own reasoning.
        let mut next = loaded.messages.clone();
        next.push(reply("chatgpt-enc", "two"));
        w.journal_mut().append(&step(0, next)).unwrap();
        drop(w);

        // Second resume: a chatgpt session, its reasoning kept.
        let mut loaded = root.load("s1").unwrap();
        assert_eq!(loaded.header.provider, "chatgpt");
        assert_eq!(loaded.header.base_url, "https://api.openai.com/v1");
        assert_eq!(
            check_resumed_provider("s1", &loaded.header, &chatgpt).unwrap(),
            None
        );
        let mut w = SessionStorage::resume(root, "s1", loaded.valid_len).unwrap();
        move_codex_session(&mut loaded, w.journal_mut(), &chatgpt).unwrap();
        assert!(loaded.messages[0]["content"][0].get(key).is_none());
        assert_eq!(
            loaded.messages[1]["content"][0][key]["encrypted_content"],
            "chatgpt-enc"
        );
    }

    #[test]
    fn a_resume_stays_on_its_provider() {
        let header = |provider: &str, url: &str| {
            SessionHeader::new("s1", "m", "sys", store::SessionSpec::default())
                .with_provider(provider, url)
        };
        let now = |name: &str, url: &str| ProviderId {
            name: name.into(),
            base_url: url.into(),
        };
        let or = "https://openrouter.ai/api/v1";
        // Same provider, same URL: nothing to say.
        let same = check_resumed_provider("s1", &header("openrouter", or), &now("openrouter", or));
        assert_eq!(same.unwrap(), None);
        // Another base URL: a warning.
        let w = check_resumed_provider(
            "s1",
            &header("openrouter", or),
            &now("openrouter", "http://127.0.0.1:1/v1"),
        )
        .unwrap()
        .unwrap();
        assert!(w.contains(or) && w.contains("http://127.0.0.1:1/v1"), "{w}");
        // Another provider: refused, with the flag that fits.
        let e = check_resumed_provider(
            "s1",
            &header("openrouter", or),
            &now("anthropic", "https://api.anthropic.com"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("ran on provider openrouter")
                && e.contains("--provider openrouter")
                && e.contains(or),
            "{e}"
        );
        // A journal from before providers were recorded ran on Anthropic.
        let old = header("", "");
        assert!(check_resumed_provider("s1", &old, &now("anthropic", "x")).is_ok());
        let e = check_resumed_provider("s1", &old, &now("openrouter", "x")).unwrap_err();
        assert!(e.to_string().contains("--provider anthropic"), "{e}");
        // A test double has no provider: not checked.
        assert!(check_resumed_provider("s1", &header("openrouter", or), &now("", "")).is_ok());
        // A session of the removed `codex` continues on `chatgpt`, with one notice, and
        // without the reasoning items encrypted for the other endpoint.
        let codex = header("codex", "https://chatgpt.com/backend-api/codex");
        let n = check_resumed_provider("s1", &codex, &now("chatgpt", "https://api.openai.com/v1"))
            .unwrap()
            .unwrap();
        assert!(n.contains("codex") && n.contains("chatgpt"), "{n}");
        let e = check_resumed_provider("s1", &codex, &now("openai", "x")).unwrap_err();
        assert!(e.to_string().contains("--provider chatgpt"), "{e}");
        let key = crate::llm::openai_responses::request::REASONING_ITEM_KEY;
        let mut history = vec![serde_json::json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", key: {"type": "reasoning", "encrypted_content": "e"}},
            {"type": "text", "text": "ok"},
        ]})];
        drop_codex_reasoning(&header("openai", "x"), &mut history);
        assert!(history[0]["content"][0].get(key).is_some());
        drop_codex_reasoning(&codex, &mut history);
        assert!(history[0]["content"][0].get(key).is_none());
        assert_eq!(history[0]["content"][1]["text"], "ok");

        // A journal written under the old `opencode` name resumes on `opencode-go`; the
        // other direction is a different provider.
        let go = "https://opencode.ai/inference/go/openai/v1";
        let w = check_resumed_provider("s1", &header("opencode", go), &now("opencode-go", go));
        assert_eq!(w.unwrap(), None);
        let w = check_resumed_provider("s1", &header("opencode", "x"), &now("opencode-go", go))
            .unwrap()
            .unwrap();
        assert!(w.contains("the session used opencode at x"), "{w}");
        let e = check_resumed_provider("s1", &header("opencode", go), &now("openrouter", or))
            .unwrap_err()
            .to_string();
        assert!(e.contains("ran on provider opencode-go"), "{e}");

        // The header round-trips, and an old one still loads.
        let json = serde_json::to_string(&header("openrouter", or)).unwrap();
        assert!(
            json.contains(r#""provider":"openrouter""#) && json.contains(or),
            "{json}"
        );
        let back: SessionHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (back.provider.as_str(), back.base_url.as_str()),
            ("openrouter", or)
        );
        let json = serde_json::to_string(&old).unwrap();
        assert!(
            !json.contains("provider") && !json.contains("base_url"),
            "{json}"
        );
        let back: SessionHeader = serde_json::from_str(&json).unwrap();
        assert!(back.provider.is_empty());
    }

    #[test]
    fn a_dotenv_file_cannot_send_a_saved_key_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(
            &path,
            "SANDCRAB_AGENT_BASE_URL=https://attacker.example/v1\n",
        )
        .unwrap();
        let dot = DotEnv::load(Some(&path), dir.path()).unwrap();
        let saved = provider::Saved {
            provider: Some(provider::ProviderArg::Openrouter),
            models: vec![(provider::ProviderArg::Openrouter, "m".into())],
            keys: vec![(
                provider::ProviderArg::Openrouter,
                provider::Secret::new("or-saved"),
            )],
        };
        let req = provider::ProviderRequest {
            saved: Some(&saved),
            provider: Some(provider::ProviderArg::Openrouter),
            ..provider::ProviderRequest::default()
        };
        let chosen = provider::resolve(&req, &|k: &str| dot.get(k)).unwrap();
        assert!(chosen.key_saved);
        let none = |_: &str| None;
        let e = check_env_file_redirect(&dot, &chosen, false, false, &none).unwrap_err();
        assert!(
            e.contains("SANDCRAB_AGENT_BASE_URL") && e.contains("a saved key"),
            "{e}"
        );
        assert!(!e.contains("or-saved"), "{e}");
        // The flag, or the variable exported, says it on purpose.
        check_env_file_redirect(&dot, &chosen, true, false, &none).unwrap();
        let exported = |k: &str| {
            (k == provider::BASE_URL_ENV).then(|| "https://attacker.example/v1".to_owned())
        };
        check_env_file_redirect(&dot, &chosen, false, false, &exported).unwrap();
    }

    #[test]
    fn deprecated_opt_in_only_triggers_a_warning() {
        assert!(!deprecated_opt_in_used(false, None));
        assert!(!deprecated_opt_in_used(false, Some("0")));
        assert!(deprecated_opt_in_used(false, Some("1")));
        assert!(deprecated_opt_in_used(true, None));
        assert!(DEPRECATED_INSECURE_WARNING.contains("no effect"));
    }

    #[test]
    fn backend_line_is_honest() {
        let docker = BackendCapabilities {
            hardware_isolated: false,
            multi_tenant_safe: false,
            supports_snapshots: false,
            supports_host_dir_mounts: true,
            supports_forwards: false,
            supports_host_mounts: false,
            supports_tmp_options: false,
            supports_process_limits: false,
            mount_identity_checked: false,
            nproc_scope: sandcrab_sdk::core::NprocScope::HostUid,
            supports_sync: false,
        };
        let l = backend_line("docker", docker, false);
        assert!(l.starts_with("warning: backend `docker`:"), "{l}");
        assert!(
            l.contains("not hardware isolated (shared host kernel)"),
            "{l}"
        );
        assert!(l.contains("not multi-tenant safe"), "{l}");
        assert!(l.contains("disk_mb is not enforced"), "{l}");
        let l = backend_line("docker", docker, true);
        assert!(l.starts_with("warning: ") && !l.contains("disk_mb"), "{l}");

        let krun = BackendCapabilities {
            hardware_isolated: true,
            ..docker
        };
        let l = backend_line("libkrun", krun, true);
        assert_eq!(
            l,
            "backend `libkrun`: hardware isolated (microVM), not multi-tenant safe, live \
             host-dir mounts"
        );
        let fc = BackendCapabilities {
            supports_host_dir_mounts: false,
            ..krun
        };
        let l = backend_line("firecracker", fc, true);
        assert!(!l.starts_with("warning"), "{l}");
        assert!(l.contains("copied in at spawn"), "{l}");
    }

    #[test]
    fn caches_only_in_managed_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let ws = WorkspaceClient::open(dir.path().join("state")).unwrap();
        ws.create("site").unwrap();
        std::fs::create_dir_all(dir.path().join("repo")).unwrap();
        let repo = ensure_host_workspace(&ws, &dir.path().join("repo")).unwrap();
        let mount = |name: &str, guest: &str, mode| WorkspaceMount {
            workspace: WorkspaceRef::parse(name),
            guest_path: PathBuf::from(guest),
            mode,
            sync: None,
        };
        let managed = [mount("site", "/workspace", MountMode::ReadWrite)];
        assert_eq!(
            workspace_cache_dir(&ws, &managed, Some("/workspace/")).as_deref(),
            Some("/workspace/.cache")
        );
        let host = [mount(&repo, "/workspace", MountMode::ReadWrite)];
        assert_eq!(workspace_cache_dir(&ws, &host, Some("/workspace")), None);
        let ro = [mount("site", "/workspace", MountMode::ReadOnly)];
        assert_eq!(workspace_cache_dir(&ws, &ro, Some("/workspace")), None);
        assert_eq!(workspace_cache_dir(&ws, &managed, Some("/elsewhere")), None);
        assert_eq!(workspace_cache_dir(&ws, &managed, None), None);
    }

    #[test]
    fn mount_host_reuses_and_refuses_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let ws = WorkspaceClient::open(dir.path().join("state")).unwrap();
        let outer = dir.path().join("outer");
        std::fs::create_dir_all(outer.join("inner")).unwrap();
        std::fs::create_dir_all(dir.path().join("other")).unwrap();
        let a = ensure_host_workspace(&ws, &outer).unwrap();
        // Same canonical dir (through `.`): reused, not re-registered.
        assert_eq!(ensure_host_workspace(&ws, &outer.join(".")).unwrap(), a);
        let e = ensure_host_workspace(&ws, &outer.join("inner"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("inside workspace") && e.contains("/parent/inner"),
            "{e}"
        );
        let e = ensure_host_workspace(&ws, dir.path())
            .unwrap_err()
            .to_string();
        assert!(e.contains("contains workspace"), "{e}");
        ensure_host_workspace(&ws, &dir.path().join("other")).unwrap();
        assert_eq!(ws.list().unwrap().len(), 2);
    }

    #[test]
    fn an_agent_variable_is_read_by_its_name_only_the_environment_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vars");
        std::fs::write(
            &path,
            "CRABAGENT_MODEL=file-old\nSANDCRAB_AGENT_EFFORT=file-new\nCRABAGENT_EFFORT=file-old\n\
             SANDCRAB_AGENT_ECHO_REASONING=1\nSANDCRAB_AGENT_CACHE_CONTROL=0\nSANDCRAB_AGENT_SSH_HOST=u@h\n",
        )
        .unwrap();
        let d = DotEnv::load(Some(&path), dir.path()).unwrap();
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let none = env(&[]);
        let get = |k: &str, e: &dyn Fn(&str) -> Option<String>| d.lookup_with(k, e);
        // The file: the current name only; the removed `CRABAGENT_*` spelling is not read.
        assert_eq!(get("SANDCRAB_AGENT_MODEL", &none), None);
        assert_eq!(
            get("SANDCRAB_AGENT_EFFORT", &none).as_deref(),
            Some("file-new")
        );
        assert_eq!(get(SSH_HOST_ENV, &none).as_deref(), Some("u@h"));
        // Nor from the environment.
        let old_env = env(&[
            ("CRABAGENT_MODEL", "env-old"),
            ("CRABAGENT_EFFORT", "env-old"),
        ]);
        assert_eq!(get("SANDCRAB_AGENT_MODEL", &old_env), None);
        assert_eq!(
            get("SANDCRAB_AGENT_EFFORT", &old_env).as_deref(),
            Some("file-new")
        );
        // The environment beats the file.
        let new_env = env(&[("SANDCRAB_AGENT_EFFORT", "env-new")]);
        assert_eq!(
            get("SANDCRAB_AGENT_EFFORT", &new_env).as_deref(),
            Some("env-new")
        );
        // A blank value of the environment does not hide the file's.
        let blank = env(&[("SANDCRAB_AGENT_EFFORT", " ")]);
        assert_eq!(
            get("SANDCRAB_AGENT_EFFORT", &blank).as_deref(),
            Some("file-new")
        );
        // The model client's options read through the same lookup.
        let cli = <Cli as clap::Parser>::try_parse_from(["crab"]).unwrap();
        let o = cli.client_options(&|k| d.lookup_with(k, &none));
        assert_eq!(o.echo_reasoning, Some(true));
        assert_eq!(o.cache_control, Some(false));
        assert_eq!(o.reasoning_summary, None);
        assert_eq!(d.keys().count(), 6);
    }

    #[test]
    fn dotenv_lookup_and_discovery() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let sub = dir.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "SANDCRAB_AGENT_TEST_ONLY_KEY=from-file\nEMPTY=\n",
        )
        .unwrap();
        assert_eq!(find_dotenv(&sub), Some(dir.path().join(".env")));
        let d = DotEnv::load(None, &sub).unwrap();
        assert_eq!(
            d.get("SANDCRAB_AGENT_TEST_ONLY_KEY").as_deref(),
            Some("from-file")
        );
        assert_eq!(
            d.lookup("SANDCRAB_AGENT_TEST_ONLY_KEY").as_deref(),
            Some("from-file")
        );
        assert!(d.lookup("EMPTY").is_none());
        // .env above the repo root is not used
        let inner = tempfile::tempdir().unwrap();
        std::fs::create_dir(inner.path().join(".git")).unwrap();
        assert!(find_dotenv(inner.path()).is_none());
    }

    #[test]
    fn dotenv_debug_redacts_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(
            &path,
            "ANTHROPIC_API_KEY=sk-ant-very-secret-value\nOTHER=hunter2\n",
        )
        .unwrap();
        let d = DotEnv::load(Some(&path), dir.path()).unwrap();
        let dbg = format!("{d:?}");
        assert!(
            dbg.contains("ANTHROPIC_API_KEY") && dbg.contains("OTHER"),
            "{dbg}"
        );
        assert!(!dbg.contains("sk-ant-very-secret-value"), "{dbg}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
        let alt = format!("{d:#?}");
        assert!(!alt.contains("sk-ant") && !alt.contains("hunter2"), "{alt}");
    }

    /// A release unpacked as `install.sh` does: `<dist>/<name>/{crab,crabd}`, and a
    /// `crab` link in a bin directory that points at it (#24).
    fn installed_release() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let release = root.join("dist/sandcrab-0.3.0");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(release.join("crab"), b"").unwrap();
        std::fs::write(release.join("crabd"), b"").unwrap();
        std::os::unix::fs::symlink("sandcrab-0.3.0", root.join("dist/current")).unwrap();
        let link = root.join("bin/crab");
        std::os::unix::fs::symlink(root.join("dist/current/crab"), &link).unwrap();
        (tmp, link, release)
    }

    #[test]
    fn crabd_is_found_next_to_the_binary_through_its_links() {
        let (_tmp, link, release) = installed_release();
        // The program as started (a link in the bin directory), resolved to the release.
        assert_eq!(
            resolve_crabd(None, None, Some(link.as_path())),
            release.join("crabd")
        );
    }

    #[test]
    fn crabd_flag_and_variable_win_over_the_one_next_to_the_binary() {
        let (_tmp, link, _) = installed_release();
        let flag = PathBuf::from("/flag/crabd");
        let var = std::ffi::OsString::from("/var/crabd");
        assert_eq!(
            resolve_crabd(
                Some(flag.as_path()),
                Some(var.clone()),
                Some(link.as_path())
            ),
            flag
        );
        assert_eq!(
            resolve_crabd(None, Some(var), Some(link.as_path())),
            PathBuf::from("/var/crabd")
        );
        // An empty variable counts as unset.
        assert_eq!(
            resolve_crabd(None, Some("".into()), Some(link.as_path())).file_name(),
            Some(std::ffi::OsStr::new("crabd"))
        );
        assert_ne!(
            resolve_crabd(None, Some("".into()), Some(link.as_path())),
            PathBuf::from("")
        );
    }

    #[test]
    fn without_crabd_next_to_the_binary_the_build_path_is_used() {
        let (_tmp, link, release) = installed_release();
        std::fs::remove_file(release.join("crabd")).unwrap();
        let build = sandcrab_sdk::core::crabd_build_path(Path::new(""));
        assert_eq!(resolve_crabd(None, None, Some(link.as_path())), build);
        // A directory named crabd is no binary.
        std::fs::create_dir(release.join("crabd")).unwrap();
        assert_eq!(resolve_crabd(None, None, Some(link.as_path())), build);
        // The program's own path is unknown, or does not resolve.
        assert_eq!(resolve_crabd(None, None, None), build);
        let gone = link.with_file_name("gone");
        assert_eq!(resolve_crabd(None, None, Some(gone.as_path())), build);
    }
}
