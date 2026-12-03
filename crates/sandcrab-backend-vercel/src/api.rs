//! The owned REST client for the provider's control plane (design §5.2).
//!
//! Every provider path is in [`paths`], in this file and nowhere else. The shapes are the
//! ones recorded on 2026-12-02 in `tests/fixtures/`; the tests in `src/tests.rs` replay each
//! of them through this client.
//!
//! | Use | Method | Call |
//! | --- | --- | --- |
//! | Create | [`VercelClient::create`] | `POST /v3/sandboxes` |
//! | Status | [`VercelClient::session`], [`VercelClient::sandbox`] | `GET /v2/sandboxes/sessions/{id}`, `GET /v2/sandboxes/{name}` |
//! | Bootstrap files | [`VercelClient::mkdir`], [`VercelClient::write_files`] | `POST …/fs/mkdir`, `POST …/fs/write` |
//! | Bootstrap command | [`VercelClient::run_command`] | `POST …/cmd` |
//! | TTL change | [`VercelClient::extend_timeout`] | `POST …/extend-timeout` |
//! | Network policy | [`VercelClient::set_network_policy`] | `POST …/network-policy` |
//! | Destroy | [`VercelClient::stop`], [`VercelClient::delete`] | `POST …/stop`, `DELETE /v2/sandboxes/{name}` |
//! | Reap | [`VercelClient::list_page`], [`VercelClient::list_by_name_prefix`] | `GET /v2/sandboxes` |
//!
//! Rules of this client:
//!
//! - It never retries. A call that failed in transit may have run; the caller decides.
//! - `create` takes a slot from the create limiter or fails at once; `stop` and `delete` wait
//!   for the delete limiter ([`crate::limits`]).
//! - The token is sent only in the `Authorization` header, to the configured base, and
//!   redirects are not followed. It is scrubbed from any text the provider sends back.
//! - Response types keep the fields Sandcrab reads and ignore the rest, so a field the
//!   provider adds does not break a deployed server.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{ClientConfig, Token};
use crate::error::{ErrorKind, Result, VercelError, classify};
use crate::limits::Limiters;

/// Provider paths. Create is `/v3`, every other call `/v2`, as the provider's own SDK
/// (5.1.0) does; the two differ only in the image booted when none is named (risk R10).
pub(crate) mod paths {
    use super::encode;

    pub(crate) const CREATE_VERSION: &str = "v3";
    pub(crate) const VERSION: &str = "v2";
    pub(crate) const SANDBOXES: &str = "sandboxes";
    pub(crate) const SESSIONS: &str = "sessions";
    pub(crate) const FS: &str = "fs";
    pub(crate) const MKDIR: &str = "mkdir";
    pub(crate) const WRITE: &str = "write";
    pub(crate) const CMD: &str = "cmd";
    pub(crate) const EXTEND_TIMEOUT: &str = "extend-timeout";
    pub(crate) const NETWORK_POLICY: &str = "network-policy";
    pub(crate) const STOP: &str = "stop";

    pub(crate) fn create() -> String {
        format!("/{CREATE_VERSION}/{SANDBOXES}")
    }
    pub(crate) fn list() -> String {
        format!("/{VERSION}/{SANDBOXES}")
    }
    pub(crate) fn sandbox(name: &str) -> String {
        format!("/{VERSION}/{SANDBOXES}/{}", encode(name))
    }
    pub(crate) fn session(id: &str) -> String {
        format!("/{VERSION}/{SANDBOXES}/{SESSIONS}/{}", encode(id))
    }
    pub(crate) fn session_op(id: &str, op: &str) -> String {
        format!("{}/{op}", session(id))
    }
    pub(crate) fn session_fs(id: &str, op: &str) -> String {
        format!("{}/{FS}/{op}", session(id))
    }
}

/// Header of a file write: the existing directory the archive is extracted into.
pub(crate) const HEADER_CWD: &str = "x-cwd";
pub(crate) const CONTENT_TYPE_JSON: &str = "application/json";
pub(crate) const CONTENT_TYPE_GZIP: &str = "application/gzip";

/// Percent-encode one path segment or query value (RFC 3986 unreserved characters stay).
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One call of this client. Also names the call in errors, in logs and in the fake
/// provider's fault injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Create,
    GetSession,
    GetSandbox,
    List,
    Mkdir,
    WriteFiles,
    Command,
    ExtendTimeout,
    NetworkPolicy,
    Stop,
    Delete,
}

impl Op {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::GetSession => "get_session",
            Self::GetSandbox => "get_sandbox",
            Self::List => "list",
            Self::Mkdir => "mkdir",
            Self::WriteFiles => "write_files",
            Self::Command => "command",
            Self::ExtendTimeout => "extend_timeout",
            Self::NetworkPolicy => "network_policy",
            Self::Stop => "stop",
            Self::Delete => "delete",
        }
    }

    /// The provider's rate limit bucket this call counts against, as the
    /// `x-ratelimit-limit` of the recorded answers shows (20, 20 and 1 000 on Hobby).
    #[must_use]
    pub fn bucket(self) -> Bucket {
        match self {
            Self::Create => Bucket::Create,
            Self::Delete => Bucket::Delete,
            _ => Bucket::General,
        }
    }
}

/// A provider rate limit bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    Create,
    Delete,
    /// Reads, commands, files, stop.
    General,
}

/// The `x-ratelimit-*` headers of one answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: u64,
    pub remaining: u64,
    /// When the bucket refills, seconds since the epoch.
    pub reset_epoch_secs: u64,
}

/// `running`, `stopped`, or whatever else the provider reports.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum Status {
    Running,
    Stopped,
    /// A state not seen in the recorded answers (the documentation names `pending`,
    /// `stopping`, `failed` and others).
    Other(String),
}

impl From<String> for Status {
    fn from(s: String) -> Self {
        match s.as_str() {
            "running" => Self::Running,
            "stopped" => Self::Stopped,
            _ => Self::Other(s),
        }
    }
}

/// The public HTTPS URL of an exposed guest port. Whoever has it can reach `crabd`'s
/// listener, so it is kept like a secret: redacted `Debug`, no `Display`, never logged.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct PortUrl(String);

impl PortUrl {
    /// The URL itself, for the connector that dials it. Never log or return what this gives.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PortUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PortUrl(<redacted>)")
    }
}

/// One exposed port. The provider also answers a `subdomain`; it is part of the URL and is
/// not kept.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Route {
    pub port: u16,
    pub url: PortUrl,
}

/// The network policy as the provider stores and reports it, whichever form was sent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct StoredNetworkPolicy {
    /// `allow-all`, `deny-all` or `custom`.
    #[serde(default)]
    pub mode: String,
    #[serde(default, rename = "allowedDomains")]
    pub allowed_domains: Vec<String>,
    #[serde(default, rename = "deniedCIDRs")]
    pub denied_cidrs: Vec<String>,
}

/// A named sandbox. It outlives its session: a stopped sandbox stays listed, and keeps its
/// name taken, until it is deleted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sandbox {
    pub name: String,
    #[serde(default)]
    pub current_session_id: Option<String>,
    pub status: Status,
    /// `<repository>@sha256:<digest>`. Absent on the legacy runtime.
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub vcpus: u32,
    /// MiB.
    #[serde(default)]
    pub memory: u64,
    /// Milliseconds.
    #[serde(default)]
    pub timeout: u64,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    #[serde(default)]
    pub network_policy: Option<StoredNetworkPolicy>,
    /// Milliseconds since the epoch.
    #[serde(default)]
    pub created_at: Option<u64>,
    /// Milliseconds since the epoch; only while a session runs.
    #[serde(default)]
    pub expires_at: Option<u64>,
}

/// One run of a sandbox VM.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub status: Status,
    /// `requested` or `timeout`, once stopped.
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub vcpus: u32,
    /// MiB.
    #[serde(default)]
    pub memory: u64,
    /// Milliseconds, extensions included.
    #[serde(default)]
    pub timeout: u64,
    #[serde(default)]
    pub region: Option<String>,
    /// Where commands run and where a file write without `x-cwd` extracts.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub network_policy: Option<StoredNetworkPolicy>,
    #[serde(default)]
    pub source_sandbox_name: Option<String>,
    /// Milliseconds since the epoch.
    #[serde(default)]
    pub started_at: Option<u64>,
    /// Milliseconds since the epoch.
    #[serde(default)]
    pub stopped_at: Option<u64>,
}

/// Answer of create, and of status by name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SandboxInfo {
    pub sandbox: Sandbox,
    pub session: Session,
    #[serde(default)]
    pub routes: Vec<Route>,
}

impl SandboxInfo {
    /// The port URL of an exposed guest port.
    #[must_use]
    pub fn port_url(&self, port: u16) -> Option<&PortUrl> {
        self.routes.iter().find(|r| r.port == port).map(|r| &r.url)
    }
}

/// Answer of status by session id.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionInfo {
    pub session: Session,
    #[serde(default)]
    pub routes: Vec<Route>,
}

/// Answer of stop.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Stopped {
    pub sandbox: Sandbox,
    pub session: Session,
}

#[derive(Deserialize)]
struct SessionEnvelope {
    session: Session,
}

#[derive(Deserialize)]
struct SandboxEnvelope {
    sandbox: Sandbox,
}

#[derive(Deserialize)]
struct ListBody {
    #[serde(default)]
    sandboxes: Vec<Sandbox>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Default, Deserialize)]
struct Pagination {
    #[serde(default)]
    next: Option<String>,
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPage {
    pub sandboxes: Vec<Sandbox>,
    /// The cursor of the next page; `None` at the end.
    pub next: Option<String>,
}

/// What to list. The project is always the client's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListQuery {
    /// Sent with `sortBy=name`, which the provider requires for it.
    pub name_prefix: Option<String>,
    /// One `key:value` tag to match.
    pub tag: Option<(String, String)>,
    /// Page size, at most [`LIST_PAGE_MAX`] (a larger one is sent as that); the provider's
    /// default when `None`.
    pub limit: Option<u32>,
}

/// The network policy of a sandbox, in the form the provider takes at create and on a
/// running session (design §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// No outbound traffic, DNS included. The port URL still answers.
    DenyAll,
    /// Everything. Link-local stayed unreachable in the spike.
    AllowAll,
    /// Only what `allow` names, never what `deny_subnets` names.
    ///
    /// `allow` holds domains (`example.com`, `*.example.org`; matched by TLS SNI, so plain
    /// HTTP to them is blocked) or the single entry `*` for everything. **An empty `allow`
    /// allows nothing**, with or without `deny_subnets`: the policy then blocks all traffic.
    Custom {
        allow: Vec<String>,
        deny_subnets: Vec<String>,
    },
}

impl NetworkPolicy {
    /// Everything but the given CIDR ranges. The provider refuses `allow-all` with denied
    /// ranges; this is the form it accepts for the same effect.
    #[must_use]
    pub fn allow_all_except(deny_subnets: Vec<String>) -> Self {
        Self::Custom {
            allow: vec!["*".into()],
            deny_subnets,
        }
    }

    /// Only these domains.
    #[must_use]
    pub fn allow_domains(domains: Vec<String>) -> Self {
        Self::Custom {
            allow: domains,
            deny_subnets: Vec::new(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::DenyAll => json!({ "mode": "deny-all" }),
            Self::AllowAll => json!({ "mode": "allow-all" }),
            Self::Custom {
                allow,
                deny_subnets,
            } => {
                let mut body = serde_json::Map::new();
                if !allow.is_empty() {
                    body.insert("allow".into(), json!(allow));
                }
                if !deny_subnets.is_empty() {
                    body.insert("subnets".into(), json!({ "deny": deny_subnets }));
                }
                Value::Object(body)
            }
        }
    }
}

/// A create call. `projectId` is the client's and `persistent` is always `false`.
///
/// Nothing is validated here: the provider's refusal is returned as is. The backend checks
/// resources against the plan rules before it gets this far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSandbox {
    /// Unique per project, stopped sandboxes included.
    pub name: String,
    /// The image to boot. The backend always passes [`crate::ImageRef::as_str`]; `None` (the
    /// provider's default image) exists for the recorded exchanges and for `doctor`.
    pub image: Option<String>,
    /// Guest ports to expose, at most 15. Each gets a port URL.
    pub ports: Vec<u16>,
    /// The session's timeout; the provider wants at least one second and at most the plan's
    /// limit.
    pub timeout: Duration,
    /// 1 or an even number.
    pub vcpus: u32,
    pub region: Option<String>,
    /// Always part of the create call, so a sandbox never runs with a wider policy than asked.
    pub network_policy: NetworkPolicy,
    /// At most 5. Sent as an object: the provider refuses an array.
    pub tags: BTreeMap<String, String>,
}

impl CreateSandbox {
    fn body(&self, project_id: &str) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("projectId".into(), json!(project_id));
        body.insert("name".into(), json!(self.name));
        if let Some(image) = &self.image {
            body.insert("image".into(), json!(image));
        }
        if !self.ports.is_empty() {
            body.insert("ports".into(), json!(self.ports));
        }
        body.insert("timeout".into(), json!(millis(self.timeout)));
        body.insert("resources".into(), json!({ "vcpus": self.vcpus }));
        if let Some(region) = &self.region {
            body.insert("region".into(), json!(region));
        }
        body.insert("networkPolicy".into(), self.network_policy.to_json());
        body.insert("persistent".into(), json!(false));
        if !self.tags.is_empty() {
            body.insert("tags".into(), json!(self.tags));
        }
        Value::Object(body)
    }
}

/// A command for the provider's exec API. Sandcrab runs exactly two programs this way, both
/// lifecycle steps of `crabd`; everything else goes through `crabd`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Command {
    pub command: String,
    pub args: Vec<String>,
    /// The session's `cwd` when `None`.
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Run through the image's own `sudo`. The provider answers `400 executable_not_found`
    /// when the image has none.
    pub sudo: bool,
}

impl Command {
    #[must_use]
    pub fn new(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn sudo(mut self) -> Self {
        self.sudo = true;
        self
    }

    fn body(&self) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("command".into(), json!(self.command));
        body.insert("args".into(), json!(self.args));
        if let Some(cwd) = &self.cwd {
            body.insert("cwd".into(), json!(cwd));
        }
        if !self.env.is_empty() {
            body.insert("env".into(), json!(self.env));
        }
        // Always both: without `logs` the stream carries no output, and a bootstrap command
        // that failed would be invisible (risk R15).
        body.insert("wait".into(), json!(true));
        body.insert("logs".into(), json!(true));
        if self.sudo {
            body.insert("sudo".into(), json!(true));
        }
        Value::Object(body)
    }
}

/// A finished command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// `cmd_…`.
    pub id: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: Option<u64>,
}

impl CommandOutput {
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandInfo {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) exit_code: Option<i32>,
    #[serde(default)]
    pub(crate) duration_ms: Option<u64>,
}

/// One line of a command's stream.
#[derive(Deserialize)]
pub(crate) struct StreamLine {
    #[serde(default)]
    pub(crate) command: Option<CommandInfo>,
    #[serde(default)]
    pub(crate) stream: Option<String>,
    #[serde(default)]
    pub(crate) data: Option<String>,
    #[serde(default)]
    pub(crate) error: Option<Value>,
}

/// Longest answer read for anything but a command.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// Longest command stream read. Beyond it the call fails although the command ran: the two
/// bootstrap commands print a few lines.
const MAX_COMMAND_STREAM: usize = 4 * 1024 * 1024;
/// A listing that needs more pages than this is not ours.
const MAX_LIST_PAGES: usize = 1000;
/// The largest page the provider serves: a `limit` above it is a `400` ("`limit` should be
/// <= 50", recorded 2026-12-03).
pub const LIST_PAGE_MAX: u32 = 50;
/// A retry hint beyond this is treated as this.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline of the short calls (status, list, mkdir, extend, policy, delete).
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(30);
/// Deadline of create and stop (stop is synchronous, about 1.5 s when measured).
pub const SLOW_DEADLINE: Duration = Duration::from_secs(60);
/// Deadline of a file write (a 64 MiB body took 10 s when measured).
pub const WRITE_DEADLINE: Duration = Duration::from_secs(120);

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

enum Body {
    None,
    /// `Content-Type: application/json` and no body: stop is `415` without the header.
    EmptyJson,
    Json(Value),
    Gzip {
        cwd: String,
        bytes: Vec<u8>,
    },
}

struct Call<'a> {
    op: Op,
    method: reqwest::Method,
    path: String,
    query: Vec<(&'a str, String)>,
    body: Body,
    deadline: Duration,
    max_body: usize,
}

impl<'a> Call<'a> {
    fn new(op: Op, method: reqwest::Method, path: String) -> Self {
        Self {
            op,
            method,
            path,
            query: Vec::new(),
            body: Body::None,
            deadline: DEFAULT_DEADLINE,
            max_body: MAX_BODY,
        }
    }
    fn get(op: Op, path: String) -> Self {
        Self::new(op, reqwest::Method::GET, path)
    }
    fn post(op: Op, path: String, body: Body) -> Self {
        let mut call = Self::new(op, reqwest::Method::POST, path);
        call.body = body;
        call
    }
    fn query(mut self, key: &'a str, value: impl Into<String>) -> Self {
        self.query.push((key, value.into()));
        self
    }
    fn deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

fn rate_limit(headers: &HeaderMap) -> Option<RateLimit> {
    Some(RateLimit {
        limit: header_u64(headers, "x-ratelimit-limit")?,
        remaining: header_u64(headers, "x-ratelimit-remaining")?,
        reset_epoch_secs: header_u64(headers, "x-ratelimit-reset")?,
    })
}

/// How long the provider asks us to wait after a `429`.
///
/// Built from the provider's SDK, not from a recorded answer (risk R14): `Retry-After` in
/// seconds, and when it is absent the time until `x-ratelimit-reset`. Both are optional.
fn retry_hint(headers: &HeaderMap, now_epoch_secs: u64) -> Option<Duration> {
    let secs = header_u64(headers, "retry-after").or_else(|| {
        header_u64(headers, "x-ratelimit-reset").map(|reset| reset.saturating_sub(now_epoch_secs))
    })?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        let inner_text = inner.to_string();
        if !text.contains(&inner_text) {
            text.push_str(": ");
            text.push_str(&inner_text);
        }
        source = inner.source();
    }
    text
}

/// The client. One per server: it holds the shared connection pool and the limiters.
#[derive(Debug)]
pub struct VercelClient {
    http: reqwest::Client,
    base: String,
    team_id: String,
    project_id: String,
    token: Token,
    limiters: Limiters,
    seen: Mutex<[Option<RateLimit>; 3]>,
}

impl VercelClient {
    /// Build the client. Makes no call.
    pub fn new(config: ClientConfig) -> Result<Self> {
        let base = crate::config::check_api_base(&config.api_base)?;
        config.limits.validate()?;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("sandcrab/", env!("CARGO_PKG_VERSION")));
        if base.starts_with("http://") {
            // Loopback (the fake provider): a proxy from the environment must not get it.
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| VercelError::Config(format!("HTTP client: {}", error_chain(&e))))?;
        Ok(Self {
            http,
            base,
            team_id: config.team_id,
            project_id: config.project_id,
            token: config.token,
            limiters: Limiters::new(&config.limits),
            seen: Mutex::new([None; 3]),
        })
    }

    /// The project every call of this client is scoped to.
    #[must_use]
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// The rate limit headers of the last answer in a bucket.
    #[must_use]
    pub fn last_rate_limit(&self, bucket: Bucket) -> Option<RateLimit> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[bucket as usize]
    }

    fn url(&self, call: &Call<'_>) -> String {
        let mut url = format!("{}{}?", self.base, call.path);
        for (key, value) in &call.query {
            url.push_str(key);
            url.push('=');
            url.push_str(&encode(value));
            url.push('&');
        }
        url.push_str("teamId=");
        url.push_str(&encode(&self.team_id));
        url
    }

    /// Send one call and return the body of a `2xx` answer.
    async fn send(&self, call: Call<'_>) -> Result<Vec<u8>> {
        let op = call.op;
        let deadline = call.deadline;
        let started = Instant::now();
        let outcome = match tokio::time::timeout(deadline, self.exchange(call)).await {
            Ok(outcome) => outcome,
            Err(_) => Err(VercelError::Timeout {
                op: op.name(),
                after: deadline,
            }),
        };
        let elapsed_ms = millis(started.elapsed());
        match &outcome {
            Ok(body) => {
                tracing::debug!(
                    op = op.name(),
                    elapsed_ms,
                    bytes = body.len(),
                    "vercel api call"
                );
            }
            Err(VercelError::Api(e)) => {
                tracing::debug!(
                    op = op.name(),
                    elapsed_ms,
                    status = e.status,
                    code = %e.code,
                    kind = ?e.kind,
                    "vercel api call refused"
                );
            }
            Err(e) => {
                tracing::warn!(op = op.name(), elapsed_ms, error = %e, "vercel api call failed");
            }
        }
        outcome
    }

    async fn exchange(&self, call: Call<'_>) -> Result<Vec<u8>> {
        let op = call.op;
        let transport = |e: reqwest::Error| VercelError::Transport {
            op: op.name(),
            detail: error_chain(&e.without_url()),
        };
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.token.expose()))
            .map_err(|_| VercelError::Credentials("the token cannot be a header value".into()))?;
        auth.set_sensitive(true);
        let mut request = self
            .http
            .request(call.method.clone(), self.url(&call))
            .header(AUTHORIZATION, auth);
        request = match call.body {
            Body::None => request,
            Body::EmptyJson => request.header(CONTENT_TYPE, CONTENT_TYPE_JSON),
            Body::Json(value) => request
                .header(CONTENT_TYPE, CONTENT_TYPE_JSON)
                .body(value.to_string()),
            Body::Gzip { cwd, bytes } => {
                let cwd = HeaderValue::from_str(&cwd).map_err(|_| {
                    VercelError::Config(format!(
                        "`{cwd}` cannot be sent as the {HEADER_CWD} header"
                    ))
                })?;
                request
                    .header(CONTENT_TYPE, CONTENT_TYPE_GZIP)
                    .header(HEADER_CWD, cwd)
                    .body(bytes)
            }
        };
        let mut response = request.send().await.map_err(transport)?;
        let status = response.status().as_u16();
        let seen = rate_limit(response.headers());
        let hint = retry_hint(response.headers(), epoch_secs());

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            if body.len() + chunk.len() > call.max_body {
                return Err(VercelError::Decode {
                    op: op.name(),
                    detail: format!("the answer is larger than {} bytes", call.max_body),
                });
            }
            body.extend_from_slice(&chunk);
        }

        if let Some(seen) = seen {
            self.seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[op.bucket() as usize] =
                Some(seen);
        }
        let limiter = match op {
            Op::Create => Some(&self.limiters.create),
            Op::Stop | Op::Delete => Some(&self.limiters.delete),
            _ => None,
        };

        if (200..300).contains(&status) {
            // The provider's bucket is empty: hand out nothing until it says it refills.
            if let (Some(limiter), Some(seen)) = (limiter, seen)
                && seen.remaining == 0
                && op.bucket() != Bucket::General
            {
                let wait = seen.reset_epoch_secs.saturating_sub(epoch_secs());
                if wait > 0 {
                    limiter.close_for(Duration::from_secs(wait).min(Duration::from_secs(60)));
                }
            }
            return Ok(body);
        }

        let mut error = classify(status, &body);
        error.scrub(self.token.expose());
        if error.kind == ErrorKind::RateLimited {
            error.retry_after = hint;
            error.limit = seen.map(|s| s.limit);
            if let Some(limiter) = limiter {
                limiter.close_for(hint.unwrap_or(Duration::from_secs(1)));
            }
        }
        Err(VercelError::Api(error))
    }

    async fn send_json<T: DeserializeOwned>(&self, call: Call<'_>) -> Result<T> {
        let op = call.op;
        let body = self.send(call).await?;
        decode(op, &body)
    }

    /// Create a sandbox and start its first session. Fails at once with
    /// [`VercelError::LocalLimit`] when the create limiter is empty.
    ///
    /// A `404` here means the image is not in the registry
    /// ([`ErrorKind::ImageNotFound`]): create names nothing else that could be missing.
    pub async fn create(&self, request: &CreateSandbox) -> Result<SandboxInfo> {
        self.limiters.create_slot()?;
        let call = Call::post(
            Op::Create,
            paths::create(),
            Body::Json(request.body(&self.project_id)),
        )
        .deadline(SLOW_DEADLINE);
        self.send_json(call).await.map_err(|err| match err {
            VercelError::Api(mut api) if api.kind == ErrorKind::NotFound => {
                api.kind = ErrorKind::ImageNotFound;
                VercelError::Api(api)
            }
            other => other,
        })
    }

    /// Status of a session. [`ErrorKind::NotFound`] once the sandbox is deleted.
    pub async fn session(&self, session_id: &str) -> Result<SessionInfo> {
        self.send_json(Call::get(Op::GetSession, paths::session(session_id)))
            .await
    }

    /// Status of a sandbox by name, with its current session. Sends `resume=false`: a status
    /// read must never start a stopped sandbox again.
    pub async fn sandbox(&self, name: &str) -> Result<SandboxInfo> {
        let call = Call::get(Op::GetSandbox, paths::sandbox(name))
            .query("projectId", self.project_id.as_str())
            .query("resume", "false");
        self.send_json(call).await
    }

    /// One page of the project's sandboxes, stopped ones included.
    pub async fn list_page(&self, query: &ListQuery, cursor: Option<&str>) -> Result<ListPage> {
        let mut call =
            Call::get(Op::List, paths::list()).query("project", self.project_id.as_str());
        if let Some(prefix) = &query.name_prefix {
            // `namePrefix` without `sortBy=name` is a 400.
            call = call
                .query("namePrefix", prefix.as_str())
                .query("sortBy", "name");
        }
        if let Some((key, value)) = &query.tag {
            call = call.query("tags", format!("{key}:{value}"));
        }
        if let Some(limit) = query.limit {
            // Never more than the provider serves: a larger page is refused, not cut.
            call = call.query("limit", limit.min(LIST_PAGE_MAX).to_string());
        }
        if let Some(cursor) = cursor {
            call = call.query("cursor", cursor);
        }
        let body: ListBody = self.send_json(call).await?;
        Ok(ListPage {
            sandboxes: body.sandboxes,
            next: body.pagination.next,
        })
    }

    /// Every sandbox of the project whose name starts with `prefix`, running or stopped:
    /// what the reaper stops and deletes. Follows the cursor to the end.
    pub async fn list_by_name_prefix(&self, prefix: &str) -> Result<Vec<Sandbox>> {
        let query = ListQuery {
            name_prefix: Some(prefix.to_owned()),
            tag: None,
            limit: Some(LIST_PAGE_MAX),
        };
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let page = self.list_page(&query, cursor.as_deref()).await?;
            all.extend(page.sandboxes);
            match page.next {
                Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
                _ => return Ok(all),
            }
        }
        Err(VercelError::Decode {
            op: Op::List.name(),
            detail: format!("the listing did not end after {MAX_LIST_PAGES} pages"),
        })
    }

    /// Create a directory in the guest, for [`Self::write_files`] to extract into.
    pub async fn mkdir(&self, session_id: &str, path: &str) -> Result<()> {
        let call = Call::post(
            Op::Mkdir,
            paths::session_fs(session_id, paths::MKDIR),
            Body::Json(json!({ "path": path })),
        );
        self.send(call).await.map(drop)
    }

    /// Extract a `tar.gz` into `cwd` in the guest. `cwd` must exist ([`Self::mkdir`]); the
    /// provider answers `400` with `tar`'s stderr otherwise, and for an entry with `..` or a
    /// body that is not gzip. Modes and symlinks are kept; files belong to the command user.
    pub async fn write_files(&self, session_id: &str, cwd: &str, tar_gz: Vec<u8>) -> Result<()> {
        let call = Call::post(
            Op::WriteFiles,
            paths::session_fs(session_id, paths::WRITE),
            Body::Gzip {
                cwd: cwd.to_owned(),
                bytes: tar_gz,
            },
        )
        .deadline(WRITE_DEADLINE);
        self.send(call).await.map(drop)
    }

    /// Run a command and wait for it, with its output. `deadline` bounds the whole call; a
    /// command still running then is not stopped by this client.
    ///
    /// A command that ran and failed is `Ok` with a non-zero `exit_code`. A command that
    /// could not start is an error (`command_failed`, `executable_not_found`), as is one on a
    /// stopped session ([`ErrorKind::SandboxStopped`]).
    pub async fn run_command(
        &self,
        session_id: &str,
        command: &Command,
        deadline: Duration,
    ) -> Result<CommandOutput> {
        let mut call = Call::post(
            Op::Command,
            paths::session_op(session_id, paths::CMD),
            Body::Json(command.body()),
        )
        .deadline(deadline);
        call.max_body = MAX_COMMAND_STREAM;
        let body = self.send(call).await?;
        let mut output = parse_command_stream(&body)?;
        // Guest output is not ours: it could echo anything, the token included.
        for text in [&mut output.stdout, &mut output.stderr] {
            if text.contains(self.token.expose()) {
                *text = text.replace(self.token.expose(), "[redacted]");
            }
        }
        Ok(output)
    }

    /// Add `by` to the session's timeout. A refusal (`sandbox_timeout_invalid` past the
    /// plan's limit) is returned as is.
    pub async fn extend_timeout(&self, session_id: &str, by: Duration) -> Result<Session> {
        let call = Call::post(
            Op::ExtendTimeout,
            paths::session_op(session_id, paths::EXTEND_TIMEOUT),
            Body::Json(json!({ "duration": millis(by) })),
        );
        let body: SessionEnvelope = self.send_json(call).await?;
        Ok(body.session)
    }

    /// Change the network policy of a running session. Spawn does not use it (the policy is
    /// in the create call); it is here for a later live change.
    pub async fn set_network_policy(
        &self,
        session_id: &str,
        policy: &NetworkPolicy,
    ) -> Result<Session> {
        let call = Call::post(
            Op::NetworkPolicy,
            paths::session_op(session_id, paths::NETWORK_POLICY),
            Body::Json(policy.to_json()),
        );
        let body: SessionEnvelope = self.send_json(call).await?;
        Ok(body.session)
    }

    /// Stop a session. Synchronous, and fine to repeat. Waits for the delete limiter. The
    /// sandbox stays listed, with its name taken, until [`Self::delete`].
    pub async fn stop(&self, session_id: &str) -> Result<Stopped> {
        self.limiters.delete.take().await;
        let call = Call::post(
            Op::Stop,
            paths::session_op(session_id, paths::STOP),
            Body::EmptyJson,
        )
        .deadline(SLOW_DEADLINE);
        self.send_json(call).await
    }

    /// Delete a sandbox by name. Waits for the delete limiter. A second delete is
    /// [`ErrorKind::NotFound`] ([`VercelError::is_not_found`]). The provider accepts the
    /// delete of a running sandbox, but nothing shows its VM stopped: stop first.
    pub async fn delete(&self, name: &str) -> Result<Sandbox> {
        self.limiters.delete.take().await;
        let call = Call::new(Op::Delete, reqwest::Method::DELETE, paths::sandbox(name))
            .query("projectId", self.project_id.as_str());
        let body: SandboxEnvelope = self.send_json(call).await?;
        Ok(body.sandbox)
    }
}

pub(crate) fn decode<T: DeserializeOwned>(op: Op, body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|e| VercelError::Decode {
        op: op.name(),
        detail: e.to_string(),
    })
}

/// Read a command's stream: JSON lines, the command first, then `{"stream","data"}` lines,
/// then the command again with its `exitCode`.
pub(crate) fn parse_command_stream(body: &[u8]) -> Result<CommandOutput> {
    let bad = |detail: String| VercelError::Decode {
        op: Op::Command.name(),
        detail,
    };
    let mut last: Option<CommandInfo> = None;
    let mut stdout = String::new();
    let mut stderr = String::new();
    for line in body.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line: StreamLine =
            serde_json::from_slice(line).map_err(|e| bad(format!("a line of the stream: {e}")))?;
        if line.error.is_some() {
            // An error inside a `200` stream: the same shape as an error body.
            let raw = json!({ "error": line.error }).to_string();
            return Err(VercelError::Api(classify(200, raw.as_bytes())));
        }
        if let Some(command) = line.command {
            last = Some(command);
        }
        if let Some(data) = line.data {
            match line.stream.as_deref() {
                Some("stderr") => stderr.push_str(&data),
                _ => stdout.push_str(&data),
            }
        }
    }
    let command = last.ok_or_else(|| bad("the stream names no command".into()))?;
    let exit_code = command
        .exit_code
        .ok_or_else(|| bad("the stream ended without an exit code".into()))?;
    Ok(CommandOutput {
        id: command.id,
        exit_code,
        stdout,
        stderr,
        duration_ms: command.duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_keeps_unreserved_only() {
        assert_eq!(encode("sc-ab_1.2~x"), "sc-ab_1.2~x");
        assert_eq!(encode("a/b?c=d&e f:g"), "a%2Fb%3Fc%3Dd%26e%20f%3Ag");
        assert_eq!(encode("é"), "%C3%A9");
        // A name cannot leave its path segment.
        assert_eq!(
            paths::sandbox("../sessions/x"),
            "/v2/sandboxes/..%2Fsessions%2Fx"
        );
        assert_eq!(paths::create(), "/v3/sandboxes");
        assert_eq!(
            paths::session_fs("sbx_1", paths::WRITE),
            "/v2/sandboxes/sessions/sbx_1/fs/write"
        );
    }

    #[test]
    fn network_policy_bodies_are_the_verified_forms() {
        assert_eq!(
            NetworkPolicy::DenyAll.to_json(),
            json!({"mode": "deny-all"})
        );
        assert_eq!(
            NetworkPolicy::AllowAll.to_json(),
            json!({"mode": "allow-all"})
        );
        assert_eq!(
            NetworkPolicy::allow_all_except(vec!["169.254.0.0/16".into()]).to_json(),
            json!({"allow": ["*"], "subnets": {"deny": ["169.254.0.0/16"]}})
        );
        assert_eq!(
            NetworkPolicy::allow_domains(vec!["example.com".into(), "*.example.org".into()])
                .to_json(),
            json!({"allow": ["example.com", "*.example.org"]})
        );
        // Never the refused form: `allow-all` with denied ranges.
        let body = NetworkPolicy::allow_all_except(vec!["10.0.0.0/8".into()]).to_json();
        assert!(body.get("mode").is_none() && body.get("deniedCIDRs").is_none());
    }

    #[test]
    fn retry_hint_prefers_retry_after_and_falls_back_to_the_reset() {
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut map = HeaderMap::new();
            for (k, v) in pairs {
                map.insert(*k, HeaderValue::from_str(v).unwrap());
            }
            map
        };
        let now = 1_000_000;
        assert_eq!(
            retry_hint(
                &headers(&[("retry-after", "7"), ("x-ratelimit-reset", "1000030")]),
                now
            ),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            retry_hint(&headers(&[("x-ratelimit-reset", "1000030")]), now),
            Some(Duration::from_secs(30))
        );
        // A reset in the past is "now", not an underflow.
        assert_eq!(
            retry_hint(&headers(&[("x-ratelimit-reset", "999")]), now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_hint(&headers(&[]), now), None);
        // Not a number of seconds: no hint from it, the reset is used.
        assert_eq!(
            retry_hint(
                &headers(&[("retry-after", "soon"), ("x-ratelimit-reset", "1000005")]),
                now
            ),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            retry_hint(&headers(&[("retry-after", "99999999")]), now),
            Some(MAX_RETRY_AFTER)
        );
    }

    #[test]
    fn command_stream_edge_cases() {
        let ok = parse_command_stream(
            b"{\"command\":{\"id\":\"cmd_1\",\"exitCode\":null}}\n\
              {\"stream\":\"stdout\",\"data\":\"a\\n\"}\n\
              {\"stream\":\"stderr\",\"data\":\"b\\n\"}\n\
              {\"command\":{\"id\":\"cmd_1\",\"exitCode\":0,\"durationMs\":5}}\n",
        )
        .unwrap();
        assert_eq!((ok.stdout.as_str(), ok.stderr.as_str()), ("a\n", "b\n"));
        assert!(ok.success());
        assert_eq!(ok.duration_ms, Some(5));

        // Cut before the last line: the exit code is unknown, which is an error, not a 0.
        let cut = parse_command_stream(b"{\"command\":{\"id\":\"cmd_1\",\"exitCode\":null}}\n");
        assert!(matches!(cut, Err(VercelError::Decode { .. })), "{cut:?}");
        assert!(matches!(
            parse_command_stream(b""),
            Err(VercelError::Decode { .. })
        ));
        assert!(matches!(
            parse_command_stream(b"not json\n"),
            Err(VercelError::Decode { .. })
        ));
        let failed = parse_command_stream(
            b"{\"command\":{\"id\":\"cmd_1\"}}\n{\"error\":{\"code\":\"sandbox_stopped\",\"message\":\"gone\"}}\n",
        );
        assert_eq!(failed.unwrap_err().kind(), Some(ErrorKind::SandboxStopped));
    }
}
