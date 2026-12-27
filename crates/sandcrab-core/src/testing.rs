//! Test doubles: an in-process mock `crabd` speaking the real framing, and a fake
//! [`RuntimeBackend`] whose sandboxes are served by it.
//!
//! Compiled for this crate's tests and, with the `test-util` feature, for downstream crates.
//!
//! The mock also serves protocol 0.3's process and forward connections from scripts
//! ([`MockProcesses`], [`MockForwards`]), so the server and SDK can be tested without a real
//! guest.
//!
//! For the control reconnect: [`CutProxy`] is a connector whose connections can be cut and
//! refused, and a [`FakeBackend`] with [`FakeBackend::reconnect`] set hands out handles that
//! opt in, with a status probe that answers [`FakeBackend::status`].

mod streams;

pub use streams::{MockForwards, MockProcesses};

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_protocol::{
    BashParams, BashResult, Call, HEADER_LEN, HelloResult, METHOD_FORWARD_ACCEPT,
    METHOD_FORWARD_LISTEN, METHOD_PROCESS_OPEN, METHOD_TUNNEL_OPEN, PROTOCOL_VERSION, PingResult,
    ProtocolError, Reply, RpcMessage, RpcRequest, RpcResponse, TOOL_NAMES, ToolCall, ToolResult,
    TunnelOpenAck, TunnelOpenParams, encode_frame, features, parse_header,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::client::{BoxedStream, Connector};
use crate::{
    BackendCapabilities, BackendKind, BackendStatus, LifecycleTimings, NetworkConfig,
    NetworkPolicy, NprocScope, PublishedPort, Reconnect, ReconnectPolicy, ResolvedSpec, Result,
    RuntimeBackend, SandboxError, SandboxHandle, SandboxId, StatusProbe,
};

/// Prefix of the `hello.features` entry in which a [`MockCrabd`] reports its start id.
const MOCK_START_ID: &str = "mock.start_id=";

/// The start id a [`MockCrabd`] reports ([`MockCrabd::set_start_id`]).
#[must_use]
pub fn mock_start_id(hello: &HelloResult) -> Option<String> {
    hello
        .features
        .iter()
        .find_map(|f| f.strip_prefix(MOCK_START_ID))
        .map(str::to_owned)
}

/// A [`ReconnectPolicy`] that reads the start id as a [`MockCrabd`] reports it
/// ([`mock_start_id`]), so a restarted daemon can be played before `hello` carries the field.
#[must_use]
pub fn mock_reconnect_policy(
    initial_backoff: Duration,
    max_backoff: Duration,
    budget: Duration,
) -> ReconnectPolicy {
    ReconnectPolicy {
        start_id: mock_start_id,
        ..ReconnectPolicy::new(initial_backoff, max_backoff, budget)
    }
}

/// `bash` call with defaults.
#[must_use]
pub fn bash(command: &str) -> ToolCall {
    ToolCall::Bash(BashParams {
        command: command.into(),
        cwd: None,
        env: Default::default(),
        timeout_ms: None,
    })
}

/// Decrement `n` if positive; true if it was positive.
fn consume(n: &AtomicU32) -> bool {
    let mut cur = n.load(Ordering::SeqCst);
    while cur > 0 {
        match n.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

/// Mock `crabd`. Behaviour of `bash` by command:
/// - `sleep:<ms>:<tag>` replies after `<ms>` ms (requests are served concurrently);
/// - `hangup` closes the connection without replying;
/// - anything else replies immediately with `stdout = command`, exit 0.
///
/// `file_read` always fails with `NotFound`; other tools reply `Unimplemented`.
///
/// `tunnel.open` as a connection's first frame dials `127.0.0.1:<port>` **on the test host**
/// (standing in for guest loopback) and relays raw bytes like the real `crabd`; nothing
/// listening → `-32004`.
///
/// `process.open` runs a scripted program and `process.cancel` stops it ([`MockProcesses`]
/// lists the scripts). `forward.listen` / `forward.accept` / `forward.stats` serve the ports of
/// [`MockForwards`]; [`MockForwards::connect`] plays a program in the sandbox. `fs.identity`
/// answers the `(dev, ino)` of the path **on the test host** (like a bind mount on a shared
/// kernel).
#[derive(Debug, Clone)]
pub struct MockCrabd {
    pub protocol_version: String,
    pub default_cwd: String,
    /// `hello.features`. Default: `process.open`, `forward`, `tree_kill:subreaper`.
    pub features: Vec<String>,
    /// The next N `hello` calls fail with an internal error.
    pub hello_failures: Arc<AtomicU32>,
    /// Tool calls served so far.
    pub tool_calls: Arc<AtomicU32>,
    /// Tunnels opened (acked) so far.
    pub tunnels: Arc<AtomicU32>,
    /// Milliseconds to wait before reading the first frame of each new connection (a guest
    /// that is slow to read a `process.open`).
    pub first_frame_delay_ms: Arc<AtomicU64>,
    /// `process.open` programs of this mock "sandbox".
    pub processes: Arc<MockProcesses>,
    /// Forward ports of this mock "sandbox" (none by default).
    pub forwards: Arc<MockForwards>,
    /// The start id reported in `hello` (none by default); shared by every clone.
    pub start_id: Arc<Mutex<Option<String>>>,
}

impl Default for MockCrabd {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.to_owned(),
            default_cwd: "/workspace".to_owned(),
            features: [
                features::PROCESS_OPEN,
                features::FORWARD,
                features::TREE_KILL_SUBREAPER,
            ]
            .map(str::to_owned)
            .to_vec(),
            hello_failures: Arc::new(AtomicU32::new(0)),
            tool_calls: Arc::new(AtomicU32::new(0)),
            tunnels: Arc::new(AtomicU32::new(0)),
            first_frame_delay_ms: Arc::new(AtomicU64::new(0)),
            processes: Arc::new(MockProcesses::default()),
            forwards: Arc::new(MockForwards::new(&[])),
            start_id: Arc::default(),
        }
    }
}

impl MockCrabd {
    /// Report `id` as the start id from now on. A changed id plays a `crabd` that restarted.
    pub fn set_start_id(&self, id: &str) {
        *self.start_id.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.to_owned());
    }

    /// Serve one connection until EOF.
    pub async fn serve<S>(self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, writer) = tokio::io::split(stream);
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let mut first = true;
        let delay = self.first_frame_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        loop {
            let mut header = [0u8; HEADER_LEN];
            if reader.read_exact(&mut header).await.is_err() {
                return;
            }
            let Ok(len) = parse_header(header) else {
                return;
            };
            let mut payload = vec![0u8; len];
            if reader.read_exact(&mut payload).await.is_err() {
                return;
            }
            let Ok(RpcMessage::Request(req)) = RpcMessage::from_slice(&payload) else {
                return;
            };
            if std::mem::take(&mut first)
                && [
                    METHOD_TUNNEL_OPEN,
                    METHOD_PROCESS_OPEN,
                    METHOD_FORWARD_LISTEN,
                    METHOD_FORWARD_ACCEPT,
                ]
                .contains(&req.method.as_str())
            {
                // Nothing else holds the writer before the first request is dispatched.
                let Ok(writer) = Arc::try_unwrap(writer) else {
                    return;
                };
                let stream: BoxedStream = Box::new(reader.unsplit(writer.into_inner()));
                match req.method.as_str() {
                    METHOD_TUNNEL_OPEN => self.serve_tunnel(stream, req).await,
                    METHOD_PROCESS_OPEN => self.processes.serve_open(stream, req).await,
                    METHOD_FORWARD_LISTEN => self.forwards.serve_listen(stream, req).await,
                    _ => self.forwards.serve_accept(stream, req).await,
                }
                return;
            }
            let call = Call::from_request(&req);
            if matches!(&call, Ok(Call::Tool(ToolCall::Bash(p))) if p.command == "hangup") {
                let _ = writer.lock().await.shutdown().await;
                return;
            }
            let me = self.clone();
            let writer = Arc::clone(&writer);
            tokio::spawn(async move {
                let (delay, outcome) = match call {
                    // Answers when the program has ended: served off the connection loop.
                    Ok(Call::ProcessCancel(p)) => (
                        Duration::ZERO,
                        Ok(Reply::ProcessCancel(me.processes.cancel(&p).await)),
                    ),
                    call => me.respond(call),
                };
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let resp = RpcResponse::from_outcome(req.id, outcome);
                let frame = encode_frame(&resp).expect("encode");
                let mut w = writer.lock().await;
                let _ = w.write_all(&frame).await;
                let _ = w.flush().await;
            });
        }
    }

    /// `tunnel.open` as the first frame: dial **this host's** `127.0.0.1:<port>` (the mock's
    /// "guest loopback"), ack, then relay raw bytes with half-close until both sides are done.
    /// Nothing listening → `-32004`, like the real `crabd`.
    async fn serve_tunnel<S>(&self, mut stream: S, req: RpcRequest)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        async fn reply<S: AsyncWrite + Unpin>(stream: &mut S, resp: RpcResponse) {
            let frame = encode_frame(&resp).expect("encode");
            let _ = stream.write_all(&frame).await;
            let _ = stream.flush().await;
        }
        let params = match TunnelOpenParams::from_request(&req) {
            Ok(p) => p,
            Err(e) => {
                let resp = RpcResponse::failure(Some(req.id), &e);
                return reply(&mut stream, resp).await;
            }
        };
        let mut target =
            match tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, params.port)).await {
                Ok(t) => t,
                Err(e) => {
                    let e = if e.kind() == io::ErrorKind::ConnectionRefused {
                        ProtocolError::NotFound(format!(
                            "nothing is listening on guest port {}",
                            params.port
                        ))
                    } else {
                        ProtocolError::ExecutionFailed(e.to_string())
                    };
                    let resp = RpcResponse::failure(Some(req.id), &e);
                    return reply(&mut stream, resp).await;
                }
            };
        let ack = RpcResponse::success(req.id, TunnelOpenAck { port: params.port }.to_value());
        reply(&mut stream, ack).await;
        self.tunnels.fetch_add(1, Ordering::SeqCst);
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
    }

    fn respond(
        &self,
        call: Result<Call, ProtocolError>,
    ) -> (Duration, Result<Reply, ProtocolError>) {
        let call = match call {
            Ok(c) => c,
            Err(e) => return (Duration::ZERO, Err(e)),
        };
        match call {
            Call::Hello(_) => {
                if consume(&self.hello_failures) {
                    return (
                        Duration::ZERO,
                        Err(ProtocolError::Internal("not ready yet".into())),
                    );
                }
                let mut features = self.features.clone();
                if let Some(id) = &*self.start_id.lock().unwrap_or_else(PoisonError::into_inner) {
                    features.push(format!("{MOCK_START_ID}{id}"));
                }
                (
                    Duration::ZERO,
                    Ok(Reply::Hello(HelloResult {
                        crabd_version: "mock".into(),
                        protocol_version: self.protocol_version.clone(),
                        tools: TOOL_NAMES.iter().map(|s| (*s).to_owned()).collect(),
                        default_cwd: self.default_cwd.clone(),
                        features,
                        forward_ports: self.forwards.ports().to_vec(),
                        start_id: None,
                    })),
                )
            }
            Call::Ping => (Duration::ZERO, Ok(Reply::Ping(PingResult {}))),
            Call::ProcessCancel(p) => (
                Duration::ZERO,
                Err(ProtocolError::Internal(format!(
                    "cancel of {} is served asynchronously",
                    p.process_id
                ))),
            ),
            Call::FsIdentity(p) => (
                Duration::ZERO,
                streams::fs_identity(&p.paths).map(Reply::FsIdentity),
            ),
            Call::ForwardStats => (
                Duration::ZERO,
                Ok(Reply::ForwardStats(self.forwards.stats())),
            ),
            Call::Tool(tool) => {
                self.tool_calls.fetch_add(1, Ordering::SeqCst);
                match tool {
                    ToolCall::Bash(p) => {
                        let delay = p
                            .command
                            .strip_prefix("sleep:")
                            .and_then(|rest| rest.split(':').next())
                            .and_then(|ms| ms.parse().ok())
                            .map_or(Duration::ZERO, Duration::from_millis);
                        (
                            delay,
                            Ok(Reply::Tool(ToolResult::Bash(BashResult {
                                exit_code: Some(0),
                                signal: None,
                                stdout: p.command,
                                stderr: String::new(),
                                truncated: false,
                                timed_out: false,
                                duration_ms: 0,
                            }))),
                        )
                    }
                    ToolCall::FileRead(p) => (Duration::ZERO, Err(ProtocolError::NotFound(p.path))),
                    other => (
                        Duration::ZERO,
                        Err(ProtocolError::Unimplemented(other.name().into())),
                    ),
                }
            }
        }
    }
}

/// [`Connector`] that serves each connection with a [`MockCrabd`] over a tokio duplex.
#[derive(Debug, Clone)]
pub struct MockConnector {
    pub mock: MockCrabd,
    /// The next N connects fail with `ConnectionRefused`.
    pub fail_first: Arc<AtomicU32>,
    pub connects: Arc<AtomicU32>,
}

impl MockConnector {
    #[must_use]
    pub fn new(mock: MockCrabd) -> Self {
        Self {
            mock,
            fail_first: Arc::new(AtomicU32::new(0)),
            connects: Arc::new(AtomicU32::new(0)),
        }
    }

    #[must_use]
    pub fn failing_first(mut self, n: Arc<AtomicU32>) -> Self {
        self.fail_first = n;
        self
    }
}

#[async_trait]
impl Connector for MockConnector {
    async fn connect(&self) -> io::Result<BoxedStream> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if consume(&self.fail_first) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "mock crabd not up yet",
            ));
        }
        let (a, b) = tokio::io::duplex(1 << 16);
        tokio::spawn(self.mock.clone().serve(b));
        Ok(Box::new(a))
    }
}

/// A [`Connector`] in front of another one whose connections can be cut: every stream it
/// hands out is relayed to a stream of `inner`, and [`Self::cut`] drops both ends of every
/// relay, as a network that loses the connection does. [`Self::refuse`] makes new connects
/// fail (the guest is unreachable).
#[derive(Debug, Clone)]
pub struct CutProxy {
    inner: Arc<dyn Connector>,
    relays: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    refusing: Arc<AtomicBool>,
    connects: Arc<AtomicU32>,
}

impl CutProxy {
    #[must_use]
    pub fn new(inner: Arc<dyn Connector>) -> Self {
        Self {
            inner,
            relays: Arc::default(),
            refusing: Arc::default(),
            connects: Arc::default(),
        }
    }

    /// Cut every open connection. New connects still work.
    pub fn cut(&self) {
        let relays =
            std::mem::take(&mut *self.relays.lock().unwrap_or_else(PoisonError::into_inner));
        for relay in relays {
            relay.abort();
        }
    }

    /// Refuse (`true`) or accept (`false`) new connects. Open connections are untouched.
    pub fn refuse(&self, refuse: bool) {
        self.refusing.store(refuse, Ordering::SeqCst);
    }

    /// Connect attempts so far, refused ones included.
    #[must_use]
    pub fn connects(&self) -> u32 {
        self.connects.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Connector for CutProxy {
    async fn connect(&self) -> io::Result<BoxedStream> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if self.refusing.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the proxy refuses connections",
            ));
        }
        let mut upstream = self.inner.connect().await?;
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let relay = tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut far, &mut upstream).await;
        });
        self.relays
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(relay.abort_handle());
        Ok(Box::new(near))
    }
}

/// What a [`FakeBackend`] observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeEvent {
    Spawned(SandboxId),
    Destroyed(SandboxId),
}

/// In-memory [`RuntimeBackend`]: every sandbox is a [`MockCrabd`] reached over a duplex.
#[derive(Debug, Clone)]
pub struct FakeBackend {
    pub kind: BackendKind,
    pub caps: BackendCapabilities,
    /// Network policies this backend claims to enforce.
    pub enforced: Vec<NetworkPolicy>,
    pub mock: MockCrabd,
    /// Connect attempts to fail (shared by all sandboxes) — e.g. `u32::MAX` = never ready.
    pub connect_failures: Arc<AtomicU32>,
    /// Make `on_ready` fail.
    pub fail_on_ready: Arc<AtomicBool>,
    /// Make `destroy` fail.
    pub fail_destroy: Arc<AtomicBool>,
    /// Milliseconds each `destroy` sleeps before completing (slow teardown).
    pub destroy_delay_ms: Arc<AtomicU64>,
    /// `Some`: handles opt in to the control reconnect with this policy, and each sandbox
    /// is reached through a [`CutProxy`] ([`Self::proxy_of`]). `None` (default): they do not,
    /// like Docker, Firecracker and libkrun.
    pub reconnect: Option<ReconnectPolicy>,
    /// What the status probe of every handle answers (default: `Running`).
    pub status: Arc<Mutex<BackendStatus>>,
    /// How often a status probe was asked.
    pub status_probes: Arc<AtomicU32>,
    events: Arc<Mutex<Vec<FakeEvent>>>,
    last_spec: Arc<Mutex<Option<ResolvedSpec>>>,
    /// Each sandbox's own mock (shared counters, its own processes and forwards).
    mocks: Arc<Mutex<HashMap<SandboxId, MockCrabd>>>,
    proxies: Arc<Mutex<HashMap<SandboxId, CutProxy>>>,
}

impl FakeBackend {
    /// Hardware-isolated (Firecracker-like) fake that enforces only `disabled`. Unlike the
    /// real Firecracker backend it accepts forwards, host mounts, the `/tmp` options and the
    /// process limits (they reach [`Self::last_spec`]); clear them in `caps` to test refusals.
    #[must_use]
    pub fn new() -> Self {
        Self {
            kind: BackendKind::Firecracker,
            caps: BackendCapabilities {
                hardware_isolated: true,
                multi_tenant_safe: false,
                supports_snapshots: false,
                supports_host_dir_mounts: false,
                supports_forwards: true,
                supports_host_mounts: true,
                supports_tmp_options: true,
                supports_process_limits: true,
                mount_identity_checked: false,
                nproc_scope: NprocScope::Sandbox,
                supports_sync: false,
            },
            enforced: vec![NetworkPolicy::Disabled],
            mock: MockCrabd::default(),
            connect_failures: Arc::new(AtomicU32::new(0)),
            fail_on_ready: Arc::new(AtomicBool::new(false)),
            fail_destroy: Arc::new(AtomicBool::new(false)),
            destroy_delay_ms: Arc::new(AtomicU64::new(0)),
            reconnect: None,
            status: Arc::new(Mutex::new(BackendStatus::Running)),
            status_probes: Arc::default(),
            events: Arc::default(),
            last_spec: Arc::default(),
            mocks: Arc::default(),
            proxies: Arc::default(),
        }
    }

    /// The proxy in front of sandbox `id`'s `crabd`; only with [`Self::reconnect`] set.
    #[must_use]
    pub fn proxy_of(&self, id: SandboxId) -> Option<CutProxy> {
        self.proxies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Set what the status probes answer from now on.
    pub fn set_status(&self, status: BackendStatus) {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// Shared-kernel (Docker-like) fake enforcing `disabled` and `unrestricted`.
    #[must_use]
    pub fn shared_kernel() -> Self {
        Self {
            kind: BackendKind::Docker,
            caps: BackendCapabilities {
                hardware_isolated: false,
                multi_tenant_safe: false,
                supports_snapshots: false,
                supports_host_dir_mounts: true,
                nproc_scope: NprocScope::HostUid,
                ..Self::new().caps
            },
            enforced: vec![NetworkPolicy::Disabled, NetworkPolicy::Unrestricted],
            ..Self::new()
        }
    }

    #[must_use]
    pub fn events(&self) -> Vec<FakeEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn last_spec(&self) -> Option<ResolvedSpec> {
        self.last_spec
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The mock `crabd` of sandbox `id`: its processes and its forwards
    /// ([`MockForwards::connect`] plays a program in that sandbox).
    #[must_use]
    pub fn mock_of(&self, id: SandboxId) -> Option<MockCrabd> {
        self.mocks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    fn push(&self, e: FakeEvent) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(e);
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RuntimeBackend for FakeBackend {
    fn kind(&self) -> BackendKind {
        self.kind
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.caps
    }

    fn enforces_network_policy(&self, network: &NetworkConfig) -> bool {
        self.enforced.contains(&network.policy)
    }

    async fn spawn(&self, spec: &ResolvedSpec) -> Result<Box<dyn SandboxHandle>> {
        spec.reject_secrets()?;
        spec.reject_unsupported(self.kind, &self.caps)?;
        if !self.enforces_network_policy(&spec.network) {
            return Err(SandboxError::PolicyUnenforceable(
                spec.network.policy.to_string(),
            ));
        }
        *self
            .last_spec
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(spec.clone());
        self.push(FakeEvent::Spawned(spec.id));
        spec.timings.mark_custom("fake_started");
        let published = spec
            .ports
            .iter()
            .map(|p| PublishedPort {
                guest: p.guest,
                host: SocketAddr::from((Ipv4Addr::LOCALHOST, 40_000 + p.guest % 20_000)),
            })
            .collect();
        let ports: Vec<u16> = spec.forwards.iter().map(|f| f.guest_port).collect();
        let mock = MockCrabd {
            processes: Arc::new(MockProcesses::default()),
            forwards: Arc::new(MockForwards::new(&ports)),
            ..self.mock.clone()
        };
        self.mocks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(spec.id, mock.clone());
        let connector: Arc<dyn Connector> =
            Arc::new(MockConnector::new(mock).failing_first(Arc::clone(&self.connect_failures)));
        let connector: Arc<dyn Connector> = if self.reconnect.is_some() {
            let proxy = CutProxy::new(connector);
            self.proxies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(spec.id, proxy.clone());
            Arc::new(proxy)
        } else {
            connector
        };
        Ok(Box::new(FakeHandle {
            id: spec.id,
            connector,
            ports: published,
            timings: spec.timings.clone(),
            backend: self.clone(),
        }))
    }
}

/// Answers what [`FakeBackend::status`] holds.
#[derive(Debug)]
struct FakeProbe {
    status: Arc<Mutex<BackendStatus>>,
    asked: Arc<AtomicU32>,
}

#[async_trait]
impl StatusProbe for FakeProbe {
    async fn status(&self) -> Result<BackendStatus> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(*self.status.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct FakeHandle {
    id: SandboxId,
    connector: Arc<dyn Connector>,
    ports: Vec<PublishedPort>,
    timings: LifecycleTimings,
    backend: FakeBackend,
}

#[async_trait]
impl SandboxHandle for FakeHandle {
    fn id(&self) -> SandboxId {
        self.id
    }

    fn connector(&self) -> Arc<dyn Connector> {
        self.connector.clone()
    }

    fn published_ports(&self) -> Vec<PublishedPort> {
        self.ports.clone()
    }

    fn timings(&self) -> LifecycleTimings {
        self.timings.clone()
    }

    fn reconnect(&self) -> Option<Reconnect> {
        let policy = self.backend.reconnect?;
        Some(Reconnect {
            policy,
            probe: Arc::new(FakeProbe {
                status: Arc::clone(&self.backend.status),
                asked: Arc::clone(&self.backend.status_probes),
            }),
        })
    }

    async fn on_ready(&self) -> Result<()> {
        if self.backend.fail_on_ready.load(Ordering::SeqCst) {
            return Err(SandboxError::Backend {
                backend: self.backend.kind.to_string(),
                message: "injected ready failure".into(),
            });
        }
        Ok(())
    }

    async fn destroy(self: Box<Self>) -> Result<()> {
        let delay = self.backend.destroy_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.backend.fail_destroy.load(Ordering::SeqCst) {
            return Err(SandboxError::Backend {
                backend: self.backend.kind.to_string(),
                message: "injected destroy failure".into(),
            });
        }
        self.backend.push(FakeEvent::Destroyed(self.id));
        Ok(())
    }
}
