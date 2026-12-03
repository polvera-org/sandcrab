//! A fake provider: the calls of design §5.2 on loopback HTTP, answering in the shapes
//! recorded in `tests/fixtures/`. Every test above the REST client runs against it, so the
//! crate needs neither credentials nor the network.
//!
//! ```ignore
//! let fake = FakeProvider::start().await;
//! let client = fake.client();
//! let created = client.create(&request).await?;
//! fake.fail_next_on(Op::Stop, Fault::Server(503));
//! assert_eq!(fake.count(Op::Create), 1);
//! ```
//!
//! What it models: names unique per project until deleted, stopped sandboxes that stay
//! listed, pagination by cursor, the refusals that were recorded (unknown field, tags not an
//! object, odd vCPUs, timeout below a second or over the plan, name taken, image not found,
//! stop without a content type, `namePrefix` without `sortBy`, file write into a missing
//! directory or with a body that is not gzip, command on a stopped session, `sudo` without a
//! `sudo` binary), the stored form of every network policy, and the rate limit headers.
//!
//! What the guest does is the test's to say, through [`GuestHost`]: the URL a port gets,
//! what an uploaded archive and a command do, and what happens when the session stops. The
//! default guest accepts every upload and every command exits 0. [`guest::CrabdGuest`] is
//! the guest that runs a real `crabd` in-process behind a real WebSocket.
//!
//! Not recorded from the real API, so these answers are the fake's own guess at the
//! documented shape (risks R13 and R14): [`Fault::RateLimited`], [`Fault::PaymentRequired`],
//! [`Fault::ImageNotReady`], and the refusals of a wrong team or project.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::api::{CONTENT_TYPE_GZIP, CONTENT_TYPE_JSON, HEADER_CWD, Op, VercelClient, paths};
use crate::config::{ClientConfig, Token};
use crate::limits::Limits;

pub mod guest;

/// A minimal HTTP/1.1 server on loopback: request with `Content-Length`, one answer, keep
/// alive. Enough for `reqwest`, and no dependency.
pub(crate) mod http {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinSet;

    const MAX_HEAD: usize = 64 * 1024;
    const MAX_BODY: usize = 256 * 1024 * 1024;

    #[derive(Debug, Clone)]
    pub(crate) struct Request {
        pub(crate) method: String,
        /// The path as sent, still percent-encoded, without the query.
        pub(crate) path: String,
        /// Decoded, in the order sent.
        pub(crate) query: Vec<(String, String)>,
        /// Names in lower case.
        pub(crate) headers: BTreeMap<String, String>,
        pub(crate) body: Vec<u8>,
    }

    impl Request {
        /// The decoded path segments.
        pub(crate) fn segments(&self) -> Vec<String> {
            self.path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(percent_decode)
                .collect()
        }

        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        pub(crate) fn param(&self, name: &str) -> Option<&str> {
            self.query
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    #[derive(Debug, Clone)]
    pub(crate) struct Response {
        pub(crate) status: u16,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    pub(crate) enum Reply {
        Send(Response),
        /// Close the connection without an answer.
        Drop,
    }

    pub(crate) type ReplyFuture = Pin<Box<dyn Future<Output = Reply> + Send>>;
    pub(crate) type Handler = Arc<dyn Fn(Request) -> ReplyFuture + Send + Sync>;

    /// Stops when dropped, with every open connection.
    #[derive(Debug)]
    pub(crate) struct Server {
        pub(crate) addr: SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    pub(crate) fn percent_decode(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = (bytes[i] == b'%')
                .then(|| bytes.get(i + 1..i + 3))
                .flatten()
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(byte) => {
                    out.push(byte);
                    i += 3;
                }
                None => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub(crate) fn parse_query(query: &str) -> Vec<(String, String)> {
        query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect()
    }

    /// Bind `127.0.0.1:0` and serve until the returned [`Server`] is dropped.
    pub(crate) async fn serve(handler: Handler) -> std::io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        connections.spawn(connection(stream, handler.clone()));
                    }
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        Ok(Server { addr, task })
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    async fn connection(mut stream: TcpStream, handler: Handler) {
        let _ = stream.set_nodelay(true);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            // The head.
            let mut scanned = 0;
            let head_end = loop {
                if let Some(at) = find(&buf[scanned..], b"\r\n\r\n") {
                    break scanned + at;
                }
                scanned = buf.len().saturating_sub(3);
                if buf.len() > MAX_HEAD {
                    return;
                }
                match stream.read_buf(&mut buf).await {
                    Ok(n) if n > 0 => {}
                    _ => return,
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let mut lines = head.split("\r\n");
            let mut request_line = lines.next().unwrap_or_default().split(' ');
            let method = request_line.next().unwrap_or_default().to_owned();
            let target = request_line.next().unwrap_or_default().to_owned();
            let headers: BTreeMap<String, String> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                .collect();
            if headers.contains_key("transfer-encoding") {
                let _ = stream
                    .write_all(b"HTTP/1.1 411 Length Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
                return;
            }
            let length: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if length > MAX_BODY {
                return;
            }
            // The body.
            let body_start = head_end + 4;
            buf.reserve((body_start + length).saturating_sub(buf.len()));
            while buf.len() < body_start + length {
                match stream.read_buf(&mut buf).await {
                    Ok(n) if n > 0 => {}
                    _ => return,
                }
            }
            let body = buf[body_start..body_start + length].to_vec();
            buf.drain(..body_start + length);

            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            let request = Request {
                method,
                path: path.to_owned(),
                query: parse_query(query),
                headers,
                body,
            };
            let response = match handler(request).await {
                Reply::Send(response) => response,
                Reply::Drop => return,
            };
            let mut out = format!("HTTP/1.1 {} Fake\r\n", response.status).into_bytes();
            for (name, value) in &response.headers {
                out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
            }
            out.extend_from_slice(
                format!("content-length: {}\r\n\r\n", response.body.len()).as_bytes(),
            );
            out.extend_from_slice(&response.body);
            if stream.write_all(&out).await.is_err() {
                return;
            }
        }
    }
}

use http::{Reply, Request, Response};

/// A command the fake was asked to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCall {
    /// The sandbox's name.
    pub sandbox: String,
    pub session_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub sudo: bool,
}

/// What a command did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// An archive the fake was asked to extract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The directory named by `x-cwd`, or the session's `cwd`.
    pub cwd: String,
    pub tar_gz: Vec<u8>,
}

/// The guest side of a fake sandbox. Every method has a default, so a test overrides only
/// what it looks at.
#[async_trait]
pub trait GuestHost: Send + Sync + 'static {
    /// The port URL for an exposed port, asked once per port at create. Return the address
    /// of a listener the test owns to put something real behind it.
    async fn route_url(&self, sandbox: &str, port: u16) -> String {
        format!("https://{sandbox}-{port}.fake-sandbox.invalid")
    }

    /// A file write, after the fake checked the directory and the gzip magic. `Err` is
    /// answered as the provider answers a failed extraction, with the text as `stderr`.
    async fn write_files(&self, _sandbox: &str, _cwd: &str, _tar_gz: &[u8]) -> Result<(), String> {
        Ok(())
    }

    /// A command. `Err` is answered as `400 command_failed` (the program could not start).
    async fn run(&self, _call: &CommandCall) -> Result<CommandOutcome, String> {
        Ok(CommandOutcome::default())
    }

    /// The session ended: stopped, deleted while running, or expired.
    async fn stopped(&self, _sandbox: &str) {}
}

/// The default guest.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoGuest;

#[async_trait]
impl GuestHost for NoGuest {}

/// An answer the fake gives instead of doing the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// `429`. With `retry_after_secs` it carries `Retry-After`; without, only an
    /// `x-ratelimit-reset` `reset_in_secs` ahead.
    RateLimited {
        retry_after_secs: Option<u64>,
        reset_in_secs: u64,
    },
    /// `402`.
    PaymentRequired,
    /// `403` without a token flag: the plan or the team does not allow it.
    Forbidden,
    /// A `5xx` (or any other status) with an error body of code `internal_error`.
    Server(u16),
    /// The image exists and is not ready.
    ImageNotReady,
    /// Wait, then do the call as usual: a slow create.
    Delay(Duration),
    /// Close the connection without an answer.
    DropConnection,
}

/// One request the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub method: String,
    /// The decoded path, without the query.
    pub path: String,
    /// The call it was, if the fake knows the path.
    pub op: Option<Op>,
}

/// A sandbox as the fake holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeSandbox {
    pub name: String,
    pub session_id: String,
    pub running: bool,
    /// `requested` or `timeout`.
    pub stop_reason: Option<String>,
    /// As sent in the create call.
    pub requested_image: Option<String>,
    /// As reported back.
    pub image: String,
    pub vcpus: u32,
    pub timeout_ms: u64,
    pub region: String,
    pub ports: Vec<u16>,
    pub tags: BTreeMap<String, String>,
    /// The stored form (`mode`, `allowedDomains`, `deniedCIDRs`).
    pub network_policy: Value,
    /// Directories a file write may extract into.
    pub dirs: BTreeSet<String>,
    pub uploads: Vec<Upload>,
    pub commands: Vec<CommandCall>,
    routes: Vec<(u16, String)>,
    created_ms: u64,
    stopped_ms: Option<u64>,
}

const CWD: &str = "/vercel";
const DEFAULT_IMAGE: &str = "vercel/sandbox/universal";

struct PendingFault {
    op: Option<Op>,
    fault: Fault,
}

struct State {
    sandboxes: BTreeMap<String, FakeSandbox>,
    requests: Vec<Recorded>,
    create_bodies: Vec<Value>,
    faults: Vec<PendingFault>,
    next_id: u64,
    plan_max_timeout_ms: u64,
    known_images: Option<BTreeSet<String>>,
    reported_image: Option<String>,
    has_sudo: bool,
}

struct Inner {
    token: String,
    team_id: String,
    project_id: String,
    host: Arc<dyn GuestHost>,
    state: Mutex<State>,
}

/// The fake provider. Stops, with every connection, when dropped.
pub struct FakeProvider {
    inner: Arc<Inner>,
    server: http::Server,
}

impl std::fmt::Debug for FakeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeProvider")
            .field("addr", &self.server.addr)
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn json_response(status: u16, body: &Value) -> Response {
    Response {
        status,
        headers: vec![(
            "content-type".into(),
            "application/json; charset=utf-8".into(),
        )],
        body: body.to_string().into_bytes(),
    }
}

fn error(status: u16, code: &str, message: &str) -> Response {
    json_response(
        status,
        &json!({ "error": { "code": code, "message": message } }),
    )
}

fn bad_request(message: &str) -> Response {
    error(400, "bad_request", message)
}

fn not_found(message: &str) -> Response {
    error(404, "not_found", message)
}

const SESSION_NOT_FOUND: &str = "Vercel Sandbox not found.";

enum Target {
    Create,
    List,
    Sandbox(String),
    Session(String),
    SessionOp(String, Op),
    Unknown,
}

impl Target {
    fn of(request: &Request) -> Self {
        let segments = request.segments();
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        let method = request.method.as_str();
        match segments.as_slice() {
            // Create answers on every version; the others are served where the client calls.
            [version, s] if *s == paths::SANDBOXES && method == "POST" => {
                if *version == paths::CREATE_VERSION || *version == paths::VERSION {
                    Self::Create
                } else {
                    Self::Unknown
                }
            }
            [version, ..] if *version != paths::VERSION => Self::Unknown,
            [_, s] if *s == paths::SANDBOXES && method == "GET" => Self::List,
            [_, s, sessions, id] if *s == paths::SANDBOXES && *sessions == paths::SESSIONS => {
                if method == "GET" {
                    Self::Session((*id).to_owned())
                } else {
                    Self::Unknown
                }
            }
            [_, s, sessions, id, rest @ ..]
                if *s == paths::SANDBOXES && *sessions == paths::SESSIONS && method == "POST" =>
            {
                let op = match rest {
                    [fs, op] if *fs == paths::FS && *op == paths::MKDIR => Op::Mkdir,
                    [fs, op] if *fs == paths::FS && *op == paths::WRITE => Op::WriteFiles,
                    [op] if *op == paths::CMD => Op::Command,
                    [op] if *op == paths::EXTEND_TIMEOUT => Op::ExtendTimeout,
                    [op] if *op == paths::NETWORK_POLICY => Op::NetworkPolicy,
                    [op] if *op == paths::STOP => Op::Stop,
                    _ => return Self::Unknown,
                };
                Self::SessionOp((*id).to_owned(), op)
            }
            [_, s, name] if *s == paths::SANDBOXES && (method == "GET" || method == "DELETE") => {
                Self::Sandbox((*name).to_owned())
            }
            _ => Self::Unknown,
        }
    }

    fn op(&self, method: &str) -> Option<Op> {
        Some(match self {
            Self::Create => Op::Create,
            Self::List => Op::List,
            Self::Sandbox(_) if method == "DELETE" => Op::Delete,
            Self::Sandbox(_) => Op::GetSandbox,
            Self::Session(_) => Op::GetSession,
            Self::SessionOp(_, op) => *op,
            Self::Unknown => return None,
        })
    }
}

impl Fault {
    fn response(&self) -> Response {
        match self {
            Self::RateLimited {
                retry_after_secs,
                reset_in_secs,
            } => {
                let mut response = error(429, "rate_limited", "Too many requests.");
                if let Some(secs) = retry_after_secs {
                    response
                        .headers
                        .push(("retry-after".into(), secs.to_string()));
                }
                response.headers.extend([
                    ("x-ratelimit-limit".into(), "20".into()),
                    ("x-ratelimit-remaining".into(), "0".into()),
                    (
                        "x-ratelimit-reset".into(),
                        (now_ms() / 1000 + reset_in_secs).to_string(),
                    ),
                ]);
                response
            }
            Self::PaymentRequired => error(402, "payment_required", "Payment required."),
            Self::Forbidden => error(403, "forbidden", "Not authorized"),
            Self::Server(status) => error(*status, "internal_error", "Internal error."),
            Self::ImageNotReady => error(400, "image_not_ready", "The image is not ready."),
            Self::Delay(_) | Self::DropConnection => error(500, "internal_error", "not an answer"),
        }
    }
}

/// The stored form of a network policy body, or the provider's refusal.
fn store_policy(body: &Value) -> Result<Value, Response> {
    let Some(obj) = body.as_object() else {
        return Err(bad_request(
            "Invalid request: `networkPolicy` should be object.",
        ));
    };
    let list = |v: Option<&Value>| v.filter(|v| v.as_array().is_some()).cloned();
    let allowed = list(obj.get("allow")).or_else(|| list(obj.get("allowedDomains")));
    let denied = list(obj.get("subnets").and_then(|s| s.get("deny")))
        .or_else(|| list(obj.get("deniedCIDRs")));
    let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("custom");
    match mode {
        "allow-all" | "deny-all" => {
            if allowed.is_some() || denied.is_some() {
                return Err(bad_request(
                    "Specific network restrictions can only be set in \"custom\" mode.",
                ));
            }
            Ok(json!({ "mode": mode }))
        }
        "custom" => {
            let mut stored = Map::new();
            stored.insert("mode".into(), json!("custom"));
            if let Some(allowed) = allowed {
                stored.insert("allowedDomains".into(), allowed);
            }
            if let Some(denied) = denied {
                stored.insert("deniedCIDRs".into(), denied);
            }
            Ok(Value::Object(stored))
        }
        _ => Err(bad_request(
            "Invalid request: `networkPolicy.mode` is not valid.",
        )),
    }
}

impl FakeSandbox {
    fn status(&self) -> &'static str {
        if self.running { "running" } else { "stopped" }
    }

    fn sandbox_json(&self) -> Value {
        let mut v = json!({
            "name": self.name,
            "currentSessionId": self.session_id,
            "status": self.status(),
            "statusUpdatedAt": self.stopped_ms.unwrap_or(self.created_ms),
            "persistent": false,
            "workloadType": "sandbox",
            "region": self.region,
            "failoverRegions": [],
            "vcpus": self.vcpus,
            "memory": u64::from(self.vcpus) * 2048,
            "runtime": "node22",
            "architecture": "amd64",
            "image": self.image,
            "timeout": self.timeout_ms,
            "expiryNotificationLeadTime": 60000,
            "networkPolicy": self.network_policy,
            "cwd": CWD,
            "tags": self.tags,
            "createdAt": self.created_ms,
            "updatedAt": self.stopped_ms.unwrap_or(self.created_ms),
        });
        if self.running {
            v["expiresAt"] = json!(self.created_ms + self.timeout_ms);
        }
        v
    }

    fn session_json(&self, project_id: &str) -> Value {
        let mut v = json!({
            "id": self.session_id,
            "runtime": "node22",
            "architecture": "amd64",
            "requestedAt": self.created_ms,
            "startedAt": self.created_ms,
            "status": self.status(),
            "vcpus": self.vcpus,
            "memory": u64::from(self.vcpus) * 2048,
            "timeout": self.timeout_ms,
            "region": self.region,
            "cwd": CWD,
            "workloadType": "sandbox",
            "createdAt": self.created_ms,
            "updatedAt": self.created_ms,
            "interactivePort": 26661,
            "networkPolicy": self.network_policy,
            "sourceSandboxName": self.name,
            "projectId": project_id,
        });
        if let Some(stopped) = self.stopped_ms {
            v["stoppedAt"] = json!(stopped);
            v["stopReason"] = json!(self.stop_reason);
            v["duration"] = json!(stopped.saturating_sub(self.created_ms));
        }
        v
    }

    fn routes_json(&self) -> Value {
        self.routes
            .iter()
            .map(|(port, url)| {
                let subdomain = url
                    .split("://")
                    .nth(1)
                    .and_then(|host| host.split(['.', ':', '/']).next())
                    .unwrap_or_default();
                json!({ "url": url, "subdomain": subdomain, "port": port })
            })
            .collect()
    }

    fn stop(&mut self, reason: &str) -> bool {
        if !self.running {
            return false;
        }
        self.running = false;
        self.stop_reason = Some(reason.to_owned());
        self.stopped_ms = Some(now_ms());
        true
    }
}

const CREATE_FIELDS: &[&str] = &[
    "projectId",
    "name",
    "image",
    "ports",
    "timeout",
    "resources",
    "region",
    "networkPolicy",
    "persistent",
    "tags",
];

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn handle(self: Arc<Self>, request: Request) -> Reply {
        let target = Target::of(&request);
        let op = target.op(&request.method);
        let fault = {
            let mut st = self.state();
            st.requests.push(Recorded {
                method: request.method.clone(),
                path: format!("/{}", request.segments().join("/")),
                op,
            });
            let at = st.faults.iter().position(|f| f.op.is_none() || f.op == op);
            at.map(|at| st.faults.remove(at).fault)
        };
        match fault {
            Some(Fault::Delay(wait)) => tokio::time::sleep(wait).await,
            Some(Fault::DropConnection) => return Reply::Drop,
            Some(other) => return Reply::Send(other.response()),
            None => {}
        }

        // Credentials first, as the provider does.
        match request.header("authorization") {
            None => {
                return Reply::Send(json_response(
                    403,
                    &json!({ "error": {
                        "code": "forbidden",
                        "message": "The request is missing an authentication token",
                        "missingToken": true,
                    }}),
                ));
            }
            Some(value) if value != format!("Bearer {}", self.token) => {
                return Reply::Send(json_response(
                    403,
                    &json!({ "error": {
                        "code": "forbidden", "message": "Not authorized", "invalidToken": true,
                    }}),
                ));
            }
            Some(_) => {}
        }
        if request.param("teamId") != Some(self.team_id.as_str()) {
            // Not recorded: the fake's guess.
            return Reply::Send(error(403, "forbidden", "Not authorized"));
        }

        let mut response = match target {
            Target::Create => self.create(&request).await,
            Target::List => self.list(&request),
            Target::Sandbox(name) if request.method == "DELETE" => self.delete(&name).await,
            Target::Sandbox(name) => self.get_sandbox(&name),
            Target::Session(id) => self.get_session(&id),
            Target::SessionOp(id, op) => self.session_op(&id, op, &request).await,
            Target::Unknown => not_found("Not found."),
        };
        let limit = match op {
            Some(Op::Create | Op::Delete) => "20",
            _ => "1000",
        };
        response.headers.extend([
            ("x-ratelimit-limit".into(), limit.into()),
            ("x-ratelimit-remaining".into(), "19".into()),
            (
                "x-ratelimit-reset".into(),
                (now_ms() / 1000 + 5).to_string(),
            ),
        ]);
        Reply::Send(response)
    }

    fn check_project(&self, given: Option<&str>) -> Result<(), Response> {
        if given == Some(self.project_id.as_str()) {
            Ok(())
        } else {
            // Not recorded: the fake's guess.
            Err(not_found("Project not found."))
        }
    }

    async fn create(&self, request: &Request) -> Response {
        let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&request.body) else {
            return bad_request("Invalid request: body should be object.");
        };
        self.state().create_bodies.push(Value::Object(body.clone()));
        let Some(project) = body.get("projectId").and_then(Value::as_str) else {
            return bad_request("Invalid request: missing required property `projectId`");
        };
        if let Some(unknown) = body.keys().find(|k| !CREATE_FIELDS.contains(&k.as_str())) {
            return bad_request(&format!(
                "Invalid request: should NOT have additional property `{unknown}`."
            ));
        }
        if let Err(refusal) = self.check_project(Some(project)) {
            return refusal;
        }
        let tags: BTreeMap<String, String> = match body.get("tags") {
            None => BTreeMap::new(),
            Some(Value::Object(tags)) if tags.len() <= 5 && tags.values().all(Value::is_string) => {
                tags.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                    .collect()
            }
            Some(Value::Object(_)) => {
                return bad_request("Invalid request: `tags` should have at most 5 string values.");
            }
            Some(_) => return bad_request("Invalid request: `tags` should be object."),
        };
        let timeout_ms = body
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(300_000);
        if timeout_ms < 1000 {
            return bad_request("Invalid request: `timeout` should be >= 1000.");
        }
        let vcpus = body
            .get("resources")
            .and_then(|r| r.get("vcpus"))
            .and_then(Value::as_u64)
            .unwrap_or(2);
        if vcpus == 0 || (vcpus > 1 && vcpus % 2 == 1) {
            return bad_request("`resources.vcpus` should be even");
        }
        let ports: Vec<u16> = body
            .get("ports")
            .and_then(Value::as_array)
            .map(|ports| {
                ports
                    .iter()
                    .filter_map(|p| p.as_u64().and_then(|p| u16::try_from(p).ok()))
                    .collect()
            })
            .unwrap_or_default();
        if ports.len() > 15 {
            return bad_request("Invalid request: `ports` should NOT have more than 15 items.");
        }
        let network_policy = match body.get("networkPolicy") {
            None => json!({ "mode": "allow-all" }),
            Some(policy) => match store_policy(policy) {
                Ok(stored) => stored,
                Err(refusal) => return refusal,
            },
        };
        let requested_image = body.get("image").and_then(Value::as_str).map(str::to_owned);

        let (name, session_id) = {
            let mut st = self.state();
            if timeout_ms > st.plan_max_timeout_ms {
                return bad_request(&format!(
                    "`timeout` restricted to <= {}m on this plan.",
                    st.plan_max_timeout_ms / 60_000
                ));
            }
            if let (Some(image), Some(known)) = (&requested_image, &st.known_images)
                && !known.contains(image)
            {
                return not_found("Image not found.");
            }
            st.next_id += 1;
            let name = match body.get("name").and_then(Value::as_str) {
                Some(name) => name.to_owned(),
                None => format!("sandbox-{:06}", st.next_id),
            };
            if st.sandboxes.contains_key(&name) {
                return bad_request(&format!(
                    "A sandbox with the name '{name}' already exists for this project. Use GET /sandboxes/:name to resume it or delete it first."
                ));
            }
            (name, format!("sbx_fake{:08}", st.next_id))
        };

        // The guest comes up outside the lock: a test's host may take its time.
        let mut routes = Vec::with_capacity(ports.len());
        for port in &ports {
            routes.push((*port, self.host.route_url(&name, *port).await));
        }

        let answer = {
            let mut st = self.state();
            if st.sandboxes.contains_key(&name) {
                None
            } else {
                let fake_digest = format!("sha256:{}", "f".repeat(64));
                let image = st
                    .reported_image
                    .clone()
                    .unwrap_or_else(|| match &requested_image {
                        Some(image) if image.contains("@sha256:") => image.clone(),
                        Some(image) => {
                            let repository =
                                image.rsplit_once(':').map_or(image.as_str(), |(r, _)| r);
                            format!("{repository}@{fake_digest}")
                        }
                        None => format!("{DEFAULT_IMAGE}@{fake_digest}"),
                    });
                let sandbox = FakeSandbox {
                    name: name.clone(),
                    session_id,
                    running: true,
                    stop_reason: None,
                    requested_image,
                    image,
                    vcpus: u32::try_from(vcpus).unwrap_or(u32::MAX),
                    timeout_ms,
                    region: body
                        .get("region")
                        .and_then(Value::as_str)
                        .unwrap_or("iad1")
                        .to_owned(),
                    ports,
                    tags,
                    network_policy,
                    dirs: ["/", "/tmp", CWD].into_iter().map(str::to_owned).collect(),
                    uploads: Vec::new(),
                    commands: Vec::new(),
                    routes,
                    created_ms: now_ms(),
                    stopped_ms: None,
                };
                let answer = json!({
                    "sandbox": sandbox.sandbox_json(),
                    "session": sandbox.session_json(&self.project_id),
                    "routes": sandbox.routes_json(),
                });
                st.sandboxes.insert(name.clone(), sandbox);
                Some(answer)
            }
        };
        match answer {
            Some(answer) => json_response(200, &answer),
            None => {
                // Two creates of one name raced through the host call.
                self.host.stopped(&name).await;
                bad_request(&format!(
                    "A sandbox with the name '{name}' already exists for this project. Use GET /sandboxes/:name to resume it or delete it first."
                ))
            }
        }
    }

    fn list(&self, request: &Request) -> Response {
        let prefix = request.param("namePrefix");
        if prefix.is_some() && request.param("sortBy") != Some("name") {
            return bad_request(
                "Invalid request: `namePrefix` is only valid when `sortBy` is `name`",
            );
        }
        let tag = request.param("tags").and_then(|t| t.split_once(':'));
        let limit: usize = request
            .param("limit")
            .and_then(|l| l.parse().ok())
            .filter(|l| *l > 0)
            .unwrap_or(50);
        if limit > crate::api::LIST_PAGE_MAX as usize {
            return bad_request("Invalid request: `limit` should be <= 50.");
        }
        let offset: usize = match request.param("cursor") {
            None => 0,
            Some(cursor) => match cursor
                .strip_prefix("fake-cursor-")
                .and_then(|n| n.parse().ok())
            {
                Some(offset) => offset,
                None => return bad_request("Invalid request: `cursor` is not valid."),
            },
        };
        let st = self.state();
        let matching: Vec<&FakeSandbox> = if request.param("project")
            == Some(self.project_id.as_str())
        {
            // A BTreeMap: already sorted by name.
            st.sandboxes
                .values()
                .filter(|s| prefix.is_none_or(|p| s.name.starts_with(p)))
                .filter(|s| tag.is_none_or(|(k, v)| s.tags.get(k).map(String::as_str) == Some(v)))
                .collect()
        } else {
            Vec::new()
        };
        let page: Vec<Value> = matching
            .iter()
            .skip(offset)
            .take(limit)
            .map(|s| s.sandbox_json())
            .collect();
        let next = (offset + page.len() < matching.len())
            .then(|| format!("fake-cursor-{}", offset + page.len()));
        json_response(
            200,
            &json!({ "sandboxes": page, "pagination": { "count": page.len(), "next": next } }),
        )
    }

    fn get_sandbox(&self, name: &str) -> Response {
        let st = self.state();
        match st.sandboxes.get(name) {
            Some(s) => json_response(
                200,
                &json!({
                    "sandbox": s.sandbox_json(),
                    "session": s.session_json(&self.project_id),
                    "routes": s.routes_json(),
                }),
            ),
            None => not_found(&format!(
                "Named sandbox '{name}' not found for this project."
            )),
        }
    }

    fn get_session(&self, session_id: &str) -> Response {
        let st = self.state();
        match st.sandboxes.values().find(|s| s.session_id == session_id) {
            Some(s) => json_response(
                200,
                &json!({ "session": s.session_json(&self.project_id), "routes": s.routes_json() }),
            ),
            None => not_found(SESSION_NOT_FOUND),
        }
    }

    async fn delete(&self, name: &str) -> Response {
        let removed = self.state().sandboxes.remove(name);
        match removed {
            Some(sandbox) => {
                if sandbox.running {
                    self.host.stopped(name).await;
                }
                json_response(200, &json!({ "sandbox": sandbox.sandbox_json() }))
            }
            None => not_found(&format!("Sandbox '{name}' not found for this project.")),
        }
    }

    /// Run `f` on the sandbox of a session, or answer `404`.
    fn with_session<T>(
        &self,
        session_id: &str,
        f: impl FnOnce(&mut FakeSandbox, &PlanView) -> Result<T, Response>,
    ) -> Result<T, Response> {
        let mut st = self.state();
        let view = PlanView {
            plan_max_timeout_ms: st.plan_max_timeout_ms,
            has_sudo: st.has_sudo,
        };
        match st
            .sandboxes
            .values_mut()
            .find(|s| s.session_id == session_id)
        {
            Some(sandbox) => f(sandbox, &view),
            None => Err(not_found(SESSION_NOT_FOUND)),
        }
    }

    async fn session_op(&self, session_id: &str, op: Op, request: &Request) -> Response {
        let content_type = request.header("content-type").unwrap_or_default();
        let is_json = content_type.starts_with(CONTENT_TYPE_JSON);
        // Before the session is looked up, as recorded: a stop without the header is 415
        // even for a session that does not exist.
        if !is_json && op != Op::WriteFiles {
            return json_response(
                415,
                &json!({ "error": { "message": "Unsupported Media Type" } }),
            );
        }
        let body: Value = if is_json && !request.body.is_empty() {
            match serde_json::from_slice(&request.body) {
                Ok(body) => body,
                Err(_) => return bad_request("Invalid request: body is not JSON."),
            }
        } else {
            Value::Null
        };
        let project = self.project_id.clone();
        let stopped_error = || {
            error(
                410,
                "sandbox_stopped",
                "Sandbox has stopped execution and is no longer available",
            )
        };
        let result: Result<Response, Response> = match op {
            Op::Stop => {
                let stopped = self.with_session(session_id, |s, _| {
                    let newly = s.stop("requested");
                    let answer = json!({
                        "sandbox": s.sandbox_json(),
                        "session": s.session_json(&project),
                    });
                    Ok((newly.then(|| s.name.clone()), answer))
                });
                match stopped {
                    Ok((name, answer)) => {
                        if let Some(name) = name {
                            self.host.stopped(&name).await;
                        }
                        Ok(json_response(200, &answer))
                    }
                    Err(refusal) => Err(refusal),
                }
            }
            Op::ExtendTimeout => self.with_session(session_id, |s, view| {
                if !s.running {
                    return Err(stopped_error());
                }
                let by = body.get("duration").and_then(Value::as_u64).unwrap_or(0);
                if s.timeout_ms.saturating_add(by) > view.plan_max_timeout_ms {
                    return Err(error(
                        400,
                        "sandbox_timeout_invalid",
                        "Failed to extend timeout: extension would exceed maximum execution timeout",
                    ));
                }
                s.timeout_ms += by;
                Ok(json_response(200, &json!({ "session": s.session_json(&project) })))
            }),
            Op::NetworkPolicy => self.with_session(session_id, |s, _| {
                if !s.running {
                    return Err(stopped_error());
                }
                s.network_policy = store_policy(&body)?;
                Ok(json_response(200, &json!({ "session": s.session_json(&project) })))
            }),
            Op::Mkdir => self.with_session(session_id, |s, _| {
                if !s.running {
                    return Err(stopped_error());
                }
                let Some(path) = body.get("path").and_then(Value::as_str) else {
                    return Err(bad_request("Invalid request: missing required property `path`"));
                };
                s.dirs.insert(path.trim_end_matches('/').to_owned());
                Ok(json_response(200, &json!({})))
            }),
            Op::WriteFiles => self.write_files(session_id, request, &stopped_error).await,
            Op::Command => self.command(session_id, &body, &stopped_error).await,
            _ => Err(not_found("Not found.")),
        };
        match result {
            Ok(response) | Err(response) => response,
        }
    }

    async fn write_files(
        &self,
        session_id: &str,
        request: &Request,
        stopped_error: &impl Fn() -> Response,
    ) -> Result<Response, Response> {
        let extraction_failed = |stderr: &str| {
            json_response(
                400,
                &json!({ "error": {
                    "code": "bad_request",
                    "message": "The submitted tarball could not be extracted",
                    "stderr": stderr,
                }}),
            )
        };
        if !request
            .header("content-type")
            .unwrap_or_default()
            .starts_with(CONTENT_TYPE_GZIP)
        {
            return Err(json_response(
                415,
                &json!({ "error": { "message": "Unsupported Media Type" } }),
            ));
        }
        let (name, cwd) = self.with_session(session_id, |s, _| {
            if !s.running {
                return Err(stopped_error());
            }
            let cwd = request.header(HEADER_CWD).unwrap_or(CWD).trim_end_matches('/');
            let cwd = if cwd.is_empty() { "/" } else { cwd };
            if !request.body.starts_with(&[0x1f, 0x8b]) {
                return Err(extraction_failed(
                    "\ngzip: stdin: not in gzip format\ntar: Child returned status 1\ntar: Error is not recoverable: exiting now\n",
                ));
            }
            if !s.dirs.contains(cwd) {
                return Err(extraction_failed(&format!(
                    "tar: {cwd}: Cannot open: No such file or directory\ntar: Error is not recoverable: exiting now\n"
                )));
            }
            Ok((s.name.clone(), cwd.to_owned()))
        })?;
        if let Err(stderr) = self.host.write_files(&name, &cwd, &request.body).await {
            return Err(extraction_failed(&stderr));
        }
        self.with_session(session_id, |s, _| {
            s.uploads.push(Upload {
                cwd: cwd.clone(),
                tar_gz: request.body.clone(),
            });
            Ok(())
        })?;
        Ok(json_response(200, &json!({})))
    }

    async fn command(
        &self,
        session_id: &str,
        body: &Value,
        stopped_error: &impl Fn() -> Response,
    ) -> Result<Response, Response> {
        let strings = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let Some(command) = body.get("command").and_then(Value::as_str) else {
            return Err(bad_request(
                "Invalid request: missing required property `command`",
            ));
        };
        let sudo = body.get("sudo").and_then(Value::as_bool).unwrap_or(false);
        let call = self.with_session(session_id, |s, view| {
            if !s.running {
                return Err(stopped_error());
            }
            if sudo && !view.has_sudo {
                return Err(error(
                    400,
                    "executable_not_found",
                    "[invalid_argument] executable file not found in $PATH: sudo",
                ));
            }
            let call = CommandCall {
                sandbox: s.name.clone(),
                session_id: session_id.to_owned(),
                command: command.to_owned(),
                args: strings(body.get("args")),
                cwd: body.get("cwd").and_then(Value::as_str).map(str::to_owned),
                env: body
                    .get("env")
                    .and_then(Value::as_object)
                    .map(|env| {
                        env.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default(),
                sudo,
            };
            s.commands.push(call.clone());
            Ok(call)
        })?;
        let started = now_ms();
        let outcome = self.host.run(&call).await.map_err(|why| {
            error(
                400,
                "command_failed",
                &format!("[internal] failed to start command: {why}"),
            )
        })?;
        let id = {
            let mut st = self.state();
            st.next_id += 1;
            format!("cmd_fake{:08}", st.next_id)
        };
        let info = |exit: Option<i32>| {
            let mut v = json!({
                "id": id,
                "name": call.command,
                "args": call.args,
                "cwd": call.cwd.as_deref().unwrap_or(CWD),
                "sessionId": session_id,
                "startedAt": started,
                "exitCode": exit,
            });
            if exit.is_some() {
                v["durationMs"] = json!(now_ms().saturating_sub(started));
            }
            json!({ "command": v })
        };
        let wait = body.get("wait").and_then(Value::as_bool).unwrap_or(false);
        if !wait {
            return Ok(json_response(200, &info(None)));
        }
        let mut lines = vec![info(None)];
        if body.get("logs").and_then(Value::as_bool).unwrap_or(false) {
            for (stream, data) in [("stdout", &outcome.stdout), ("stderr", &outcome.stderr)] {
                if !data.is_empty() {
                    lines.push(json!({ "data": data, "stream": stream }));
                }
            }
        }
        lines.push(info(Some(outcome.exit_code)));
        let mut text = String::new();
        for line in lines {
            text.push_str(&line.to_string());
            text.push('\n');
        }
        Ok(Response {
            status: 200,
            headers: vec![("content-type".into(), "application/x-ndjson".into())],
            body: text.into_bytes(),
        })
    }
}

/// The parts of the state a session call reads beside its sandbox.
struct PlanView {
    plan_max_timeout_ms: u64,
    has_sudo: bool,
}

impl FakeProvider {
    /// The token the fake accepts. Not a secret, but long enough to be found in output.
    pub const TOKEN: &'static str = "fake-vercel-token-0123456789abcdef";
    pub const TEAM_ID: &'static str = "team_fake";
    pub const PROJECT_ID: &'static str = "prj_fake";

    /// Start a fake with the default guest.
    ///
    /// # Panics
    /// When loopback cannot be bound. This is test code.
    pub async fn start() -> Self {
        Self::start_with(Arc::new(NoGuest)).await
    }

    /// Start a fake whose guests are `host`.
    ///
    /// # Panics
    /// When loopback cannot be bound. This is test code.
    pub async fn start_with(host: Arc<dyn GuestHost>) -> Self {
        let inner = Arc::new(Inner {
            token: Self::TOKEN.to_owned(),
            team_id: Self::TEAM_ID.to_owned(),
            project_id: Self::PROJECT_ID.to_owned(),
            host,
            state: Mutex::new(State {
                sandboxes: BTreeMap::new(),
                requests: Vec::new(),
                create_bodies: Vec::new(),
                faults: Vec::new(),
                next_id: 0,
                plan_max_timeout_ms: 24 * 60 * 60 * 1000,
                known_images: None,
                reported_image: None,
                has_sudo: true,
            }),
        });
        let handler_inner = inner.clone();
        let handler: http::Handler = Arc::new(move |request| -> http::ReplyFuture {
            let inner = handler_inner.clone();
            Box::pin(inner.handle(request))
        });
        let server = http::serve(handler)
            .await
            .expect("the fake provider binds 127.0.0.1");
        Self { inner, server }
    }

    /// `http://127.0.0.1:<port>`, for `api_base`.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.server.addr)
    }

    /// A client config for this fake, with limiters that never get in a test's way.
    ///
    /// # Panics
    /// Never in practice: the fake's own token is valid.
    #[must_use]
    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            api_base: self.base_url(),
            team_id: Self::TEAM_ID.to_owned(),
            project_id: Self::PROJECT_ID.to_owned(),
            token: Token::new(Self::TOKEN).expect("the fake token is valid"),
            limits: Limits {
                create_burst: 10_000,
                create_per_sec: 10_000.0,
                delete_burst: 10_000,
                delete_per_sec: 10_000.0,
            },
        }
    }

    /// A client for this fake.
    ///
    /// # Panics
    /// When the HTTP client cannot be built.
    #[must_use]
    pub fn client(&self) -> VercelClient {
        VercelClient::new(self.client_config()).expect("a client for the fake provider")
    }

    /// Answer the next call, whichever it is, with `fault`. Faults queue in order.
    pub fn fail_next(&self, fault: Fault) {
        self.inner
            .state()
            .faults
            .push(PendingFault { op: None, fault });
    }

    /// Answer the next call of kind `op` with `fault`; other calls pass.
    pub fn fail_next_on(&self, op: Op, fault: Fault) {
        self.inner.state().faults.push(PendingFault {
            op: Some(op),
            fault,
        });
    }

    /// The longest session the plan allows; 24 h unless set. Create and `extend-timeout`
    /// beyond it are refused as recorded on the Hobby plan.
    pub fn set_plan_max_timeout(&self, max: Duration) {
        self.inner.state().plan_max_timeout_ms = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    }

    /// The images the registry has. Until set, every image exists.
    pub fn set_known_images(&self, images: impl IntoIterator<Item = impl Into<String>>) {
        self.inner.state().known_images = Some(images.into_iter().map(Into::into).collect());
    }

    /// Report this image for every sandbox created from now on, whatever was asked for: a
    /// registry that serves other content than the pin.
    pub fn set_reported_image(&self, image: Option<String>) {
        self.inner.state().reported_image = image;
    }

    /// Whether the image has a `sudo` binary; it has unless set.
    pub fn set_has_sudo(&self, has_sudo: bool) {
        self.inner.state().has_sudo = has_sudo;
    }

    /// End a session as the provider does at its timeout: `stopped`, reason `timeout`. The
    /// sandbox stays listed. Returns false when there is no such running sandbox.
    pub async fn expire(&self, name: &str) -> bool {
        let stopped = self
            .inner
            .state()
            .sandboxes
            .get_mut(name)
            .is_some_and(|s| s.stop("timeout"));
        if stopped {
            self.inner.host.stopped(name).await;
        }
        stopped
    }

    /// A sandbox by name, as the fake holds it. `None` once deleted.
    #[must_use]
    pub fn sandbox(&self, name: &str) -> Option<FakeSandbox> {
        self.inner.state().sandboxes.get(name).cloned()
    }

    /// Every sandbox not yet deleted, by name.
    #[must_use]
    pub fn sandboxes(&self) -> Vec<FakeSandbox> {
        self.inner.state().sandboxes.values().cloned().collect()
    }

    /// Every request received, in order, faulted ones included.
    #[must_use]
    pub fn requests(&self) -> Vec<Recorded> {
        self.inner.state().requests.clone()
    }

    /// The body of every create call received that was a JSON object, in order, refused
    /// ones included.
    #[must_use]
    pub fn create_bodies(&self) -> Vec<Value> {
        self.inner.state().create_bodies.clone()
    }

    /// How many calls of kind `op` were received.
    #[must_use]
    pub fn count(&self, op: Op) -> usize {
        self.inner
            .state()
            .requests
            .iter()
            .filter(|r| r.op == Some(op))
            .count()
    }
}
