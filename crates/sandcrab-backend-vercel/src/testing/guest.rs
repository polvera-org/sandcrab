//! [`CrabdGuest`]: a [`GuestHost`] whose sandboxes run a real `crabd`, in-process, behind a
//! real WebSocket. With it the whole backend runs against the fake provider: bootstrap
//! upload, `crabd prepare`, the WebSocket connector, `auth`, tools, processes and sync.
//!
//! ```ignore
//! let guest = CrabdGuest::new();
//! let fake = FakeProvider::start_with(Arc::new(guest.clone())).await;
//! ```
//!
//! What a fake sandbox does:
//!
//! | Provider call | Here |
//! | --- | --- |
//! | create | A loopback listener stands in for the port URL. Until `crabd` listens it answers `502`, as the provider does |
//! | file write | The archive is unpacked into a map of path to content. Nothing touches the disk |
//! | `crabd prepare --config <file>` as root (`sudo: true`, or [`CrabdGuest::with_root_commands`]) | The uploaded [`PrepareConfig`] and token are read, the sync roots and the default cwd are created, and a `sandcrab_guest::Server` starts on a loopback WebSocket with them. `crabd` must have been uploaded, unless the guest was told the image carries it |
//! | `crabd seal <path>...` as root | Recorded ([`CrabdGuest::sealed`]). Nothing is mounted |
//! | stop, delete, expiry | The server stops, open connections are cut without a close frame, and the port answers `410` |
//!
//! **The guest's filesystem is the test host's.** A sync root or a default cwd is a real
//! directory at that very path, so tests name paths inside a temporary directory. The user
//! of the prepare config and its environment are recorded and not applied: everything runs
//! as the test process.
//!
//! **Unless the guest has a root** ([`CrabdGuest::with_guest_root`]). Then every sandbox has
//! its own directory tree, `<root>/<sandbox name>/`, and guest path `/a/b` is
//! `<root>/<sandbox name>/a/b` on the test host ([`CrabdGuest::host_path`]). A mount that has
//! the same path on the host and in the sandbox is then two directories, as with a real
//! sandbox, so a copy in and a copy back are real copies. What is mapped: the sync roots and
//! the default cwd of the prepare config, `guest_path` of `workspace.import` and
//! `workspace.export`, and `cwd` of `process.open`. What is not: a path inside a tool call,
//! and whatever a program does with an absolute path (it runs on the test host and sees the
//! host's tree). A test that wants its files in the sandbox's tree gives a `cwd` and
//! relative paths. The port URL then leads to a relay that speaks WebSocket on both sides
//! and rewrites the first request of each connection; without a root it copies bytes.
//!
//! Faults a test can inject: cut every open connection ([`CrabdGuest::cut_connections`]),
//! make the port unreachable while the session runs ([`CrabdGuest::set_unreachable`],
//! [`CrabdGuest::set_new_sandboxes_unreachable`]), fail
//! the next `prepare` or `seal` ([`CrabdGuest::fail_next_prepare`],
//! [`CrabdGuest::fail_next_seal`]).

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_core::client::Connector;
use sandcrab_guest::ws::WsConfig;
use sandcrab_guest::{AuthConfig, ListenAddr, Server, ServerConfig, ToolContext};
use sandcrab_protocol::sync::{METHOD_WORKSPACE_EXPORT, METHOD_WORKSPACE_IMPORT};
use sandcrab_protocol::{
    AuthToken, HEADER_LEN, METHOD_AUTH, METHOD_PROCESS_OPEN, PrepareConfig, PrepareResult,
    encode_frame, parse_header,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::{CommandCall, CommandOutcome, GuestHost};
use crate::api::PortUrl;
use crate::ws::{WsConnector, WsTiming, tls_config};

/// Where an image for this backend carries `crabd`.
const IMAGE_CRABD: &str = "/opt/sandcrab/crabd";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the port URL of a sandbox leads to.
#[derive(Debug, Clone, Copy)]
enum Upstream {
    /// Nothing listens yet: `502`.
    NotListening,
    Up(SocketAddr),
    /// The session ended: `410`.
    Stopped,
}

/// Where guest path `guest` is under a sandbox's `root`. `None` for a relative path.
fn guest_dir(root: &Path, guest: &Path) -> Option<PathBuf> {
    guest.strip_prefix("/").ok().map(|rest| root.join(rest))
}

/// The settings a guest is built with.
#[derive(Debug, Clone, Default)]
struct Settings {
    crabd_exe: Option<PathBuf>,
    image_has_crabd: bool,
    /// The provider runs commands as root (an image without `USER`), so `crabd prepare`
    /// and `crabd seal` work without `sudo: true`.
    commands_as_root: bool,
    ws: WsConfig,
    guest_root: Option<PathBuf>,
}

#[derive(Debug)]
struct Port {
    /// With a guest root: the tree of this sandbox, and the relay rewrites paths into it.
    root: Option<PathBuf>,
    ws: WsConfig,
    upstream: Mutex<Upstream>,
    unreachable: AtomicBool,
    accepted: AtomicUsize,
    relays: Mutex<Vec<AbortHandle>>,
}

impl Port {
    fn cut(&self) {
        for relay in lock(&self.relays).drain(..) {
            relay.abort();
        }
    }
}

/// One uploaded file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestFile {
    pub mode: u32,
    pub content: Vec<u8>,
}

#[derive(Debug)]
struct Sandbox {
    /// The exposed guest port the listener stands in for.
    port_number: u16,
    port: Arc<Port>,
    accept: AbortHandle,
    files: BTreeMap<String, GuestFile>,
    prepared: Option<PrepareConfig>,
    token: Option<AuthToken>,
    sealed: Vec<String>,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.accept.abort();
        self.port.cut();
    }
}

#[derive(Debug)]
struct Inner {
    settings: Settings,
    sandboxes: Mutex<HashMap<String, Sandbox>>,
    fail_prepare: Mutex<Option<String>>,
    fail_seal: Mutex<Option<String>>,
    /// New sandboxes start unreachable.
    born_unreachable: AtomicBool,
}

/// See the [module docs](self). Cheap to clone; the clones share the sandboxes.
#[derive(Debug, Clone)]
pub struct CrabdGuest {
    inner: Arc<Inner>,
}

impl Default for CrabdGuest {
    fn default() -> Self {
        Self::new()
    }
}

impl CrabdGuest {
    /// A guest whose images carry no `crabd` (upload mode) and whose `crabd` cannot run a
    /// supervised process (`process.open` needs a `crabd` binary: [`Self::with_crabd_exe`]).
    #[must_use]
    pub fn new() -> Self {
        Self::build(Settings::default())
    }

    fn build(settings: Settings) -> Self {
        Self {
            inner: Arc::new(Inner {
                settings,
                sandboxes: Mutex::new(HashMap::new()),
                fail_prepare: Mutex::new(None),
                fail_seal: Mutex::new(None),
                born_unreachable: AtomicBool::new(false),
            }),
        }
    }

    /// The `crabd` binary the in-process server starts as `crabd supervise` for
    /// `process.open`. Set it before the first sandbox.
    #[must_use]
    pub fn with_crabd_exe(self, exe: impl Into<PathBuf>) -> Self {
        Self::build(Settings {
            crabd_exe: Some(exe.into()),
            ..self.inner.settings.clone()
        })
    }

    /// The image carries `crabd` at `/opt/sandcrab/crabd`, so nothing needs uploading.
    #[must_use]
    pub fn with_crabd_in_image(self) -> Self {
        Self::build(Settings {
            image_has_crabd: true,
            ..self.inner.settings.clone()
        })
    }

    /// The provider runs commands as root, as on an image that sets no `USER` (Sandcrab's
    /// template images): `crabd prepare` and `crabd seal` work without `sudo: true`. Without
    /// it they fail unless sent with `sudo: true`, as for the managed images' uid 1000.
    #[must_use]
    pub fn with_root_commands(self) -> Self {
        Self::build(Settings {
            commands_as_root: true,
            ..self.inner.settings.clone()
        })
    }

    /// Other WebSocket timing for the guest's `crabd` (pings, idle timeout).
    #[must_use]
    pub fn with_ws(self, ws: WsConfig) -> Self {
        Self::build(Settings {
            ws,
            ..self.inner.settings.clone()
        })
    }

    /// Give every sandbox its own directory tree under `root` (see the
    /// [module docs](self)): `<root>/<sandbox name>/`, removed when the sandbox stops.
    /// `root` is created if it is missing. Set it before the first sandbox.
    ///
    /// # Panics
    /// When `root` cannot be created or resolved. This is test code.
    #[must_use]
    pub fn with_guest_root(self, root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        std::fs::create_dir_all(&root).expect("create the guest root");
        // Resolved: `crabd` refuses a sync root that is reached through a symlink.
        let root = std::fs::canonicalize(&root).expect("resolve the guest root");
        Self::build(Settings {
            guest_root: Some(root),
            ..self.inner.settings.clone()
        })
    }

    /// The tree of `sandbox` on the test host, with a guest root.
    fn root_of(&self, sandbox: &str) -> Option<PathBuf> {
        let root = self.inner.settings.guest_root.as_ref()?;
        // A name is one path component; anything else gets no tree.
        (!sandbox.is_empty() && !sandbox.contains('/') && sandbox != "." && sandbox != "..")
            .then(|| root.join(sandbox))
    }

    /// Where guest path `guest` of `sandbox` is on the test host: under the sandbox's tree
    /// with a guest root ([`Self::with_guest_root`]), else `guest` itself.
    #[must_use]
    pub fn host_path(&self, sandbox: &str, guest: impl AsRef<Path>) -> PathBuf {
        let guest = guest.as_ref();
        self.root_of(sandbox)
            .and_then(|root| guest_dir(&root, guest))
            .unwrap_or_else(|| guest.to_path_buf())
    }

    fn with<T>(&self, sandbox: &str, f: impl FnOnce(&mut Sandbox) -> T) -> Option<T> {
        lock(&self.inner.sandboxes).get_mut(sandbox).map(f)
    }

    /// The prepare config `crabd prepare` was run with.
    #[must_use]
    pub fn prepared(&self, sandbox: &str) -> Option<PrepareConfig> {
        self.with(sandbox, |s| s.prepared.clone()).flatten()
    }

    /// The `crabd` token that was uploaded. Tests compare output against it.
    #[must_use]
    pub fn token(&self, sandbox: &str) -> Option<AuthToken> {
        self.with(sandbox, |s| s.token.clone()).flatten()
    }

    /// Every path `crabd seal` was asked to seal, in order.
    #[must_use]
    pub fn sealed(&self, sandbox: &str) -> Vec<String> {
        self.with(sandbox, |s| s.sealed.clone()).unwrap_or_default()
    }

    /// The uploaded files, by absolute path.
    #[must_use]
    pub fn files(&self, sandbox: &str) -> BTreeMap<String, GuestFile> {
        self.with(sandbox, |s| s.files.clone()).unwrap_or_default()
    }

    /// Connections the port URL accepted so far, refused ones included.
    #[must_use]
    pub fn connections(&self, sandbox: &str) -> usize {
        self.with(sandbox, |s| s.port.accepted.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Whether `crabd` runs in the sandbox.
    #[must_use]
    pub fn is_serving(&self, sandbox: &str) -> bool {
        self.with(sandbox, |s| s.stop.is_some()).unwrap_or(false)
    }

    /// Cut every open connection to the sandbox, without a close frame. `crabd` keeps
    /// running and new connections are accepted.
    pub fn cut_connections(&self, sandbox: &str) {
        self.with(sandbox, |s| s.port.cut());
    }

    /// While set, the port URL answers `502` although the session runs.
    pub fn set_unreachable(&self, sandbox: &str, unreachable: bool) {
        self.with(sandbox, |s| {
            s.port.unreachable.store(unreachable, Ordering::SeqCst);
        });
    }

    /// Whether the port URL of sandboxes created from now on answers `502` from the start:
    /// a `crabd` that the host never reaches.
    pub fn set_new_sandboxes_unreachable(&self, unreachable: bool) {
        self.inner
            .born_unreachable
            .store(unreachable, Ordering::SeqCst);
    }

    /// The next `crabd prepare` exits 1 with this on stderr, and starts nothing.
    pub fn fail_next_prepare(&self, stderr: impl Into<String>) {
        *lock(&self.inner.fail_prepare) = Some(stderr.into());
    }

    /// The next `crabd seal` exits 1 with this on stderr.
    pub fn fail_next_seal(&self, stderr: impl Into<String>) {
        *lock(&self.inner.fail_seal) = Some(stderr.into());
    }

    /// Whether `call` runs as root: through `sudo`, or because commands do.
    fn is_root(&self, call: &CommandCall) -> bool {
        call.sudo || self.inner.settings.commands_as_root
    }

    fn has_crabd(&self, sandbox: &str, command: &str) -> bool {
        (self.inner.settings.image_has_crabd && command == IMAGE_CRABD)
            || self
                .with(sandbox, |s| {
                    s.files.get(command).is_some_and(|f| f.mode & 0o111 != 0)
                })
                .unwrap_or(false)
    }

    async fn prepare(&self, call: &CommandCall, config_path: &str) -> CommandOutcome {
        let fail = |stderr: String| CommandOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("crabd prepare: {stderr}\n"),
        };
        if let Some(stderr) = lock(&self.inner.fail_prepare).take() {
            return fail(stderr);
        }
        if !self.is_root(call) {
            return fail("only root can start crabd serve as another user".into());
        }
        let Some((config, token, port_number, port, already)) = self
            .with(&call.sandbox, |s| {
                let config = s.files.get(config_path).map(|f| f.content.clone());
                (
                    config,
                    s.files.clone(),
                    s.port_number,
                    Arc::clone(&s.port),
                    s.stop.is_some(),
                )
            })
            .map(|(config, files, number, port, already)| {
                let parsed = config
                    .as_deref()
                    .map(serde_json::from_slice::<PrepareConfig>);
                let token = match &parsed {
                    Some(Ok(c)) => files
                        .get(&c.auth_token_file.display().to_string())
                        .map(|f| String::from_utf8_lossy(&f.content).into_owned()),
                    _ => None,
                };
                (parsed, token, number, port, already)
            })
        else {
            return fail("no such sandbox".into());
        };
        if already {
            return fail("crabd serve is already running".into());
        }
        let config = match config {
            Some(Ok(config)) => config,
            Some(Err(e)) => return fail(format!("{config_path}: {e}")),
            None => return fail(format!("read {config_path}: No such file or directory")),
        };
        let Some(token) = token.and_then(|t| AuthToken::parse(&t).ok()) else {
            return fail(format!(
                "token file {}: missing or not a token",
                config.auth_token_file.display()
            ));
        };
        // With a guest root, the sandbox's own tree; else the test host's.
        let tree = self.root_of(&call.sandbox);
        if self.inner.settings.guest_root.is_some() && tree.is_none() {
            return fail("the sandbox name is not a directory name".into());
        }
        let at = |guest: &Path| match &tree {
            Some(tree) => guest_dir(tree, guest),
            None => Some(guest.to_path_buf()),
        };
        let mut sync_roots = Vec::new();
        for guest in &config.sync_roots {
            let Some(root) = at(guest) else {
                return fail(format!("{} is not absolute", guest.display()));
            };
            let empty = match std::fs::read_dir(&root) {
                Ok(mut entries) => entries.next().is_none(),
                Err(_) => std::fs::create_dir_all(&root).is_ok(),
            };
            if !empty {
                return fail(format!(
                    "{} exists and is not empty, or cannot be created",
                    guest.display()
                ));
            }
            sync_roots.push(root);
        }
        let Some(default_cwd) = at(&config.default_cwd) else {
            return fail(format!("{} is not absolute", config.default_cwd.display()));
        };
        if let Err(e) = std::fs::create_dir_all(&default_cwd) {
            return fail(format!("create {}: {e}", config.default_cwd.display()));
        }

        let mut server = ServerConfig::new(ListenAddr::Ws("127.0.0.1:0".into()));
        server.auth = Some(AuthConfig::new(token.clone()));
        server.shutdown_grace = Duration::from_millis(200);
        server.sync.roots = sync_roots;
        server.sync.linger = Duration::from_millis(100);
        server.ws = self.inner.settings.ws.clone();
        if let Some(exe) = &self.inner.settings.crabd_exe {
            server.supervisor.exe = exe.clone();
        }
        let server = match Server::bind(server, Arc::new(ToolContext::new(&default_cwd))).await {
            Ok(server) => server,
            Err(e) => return fail(format!("crabd serve ended before it listened: {e}")),
        };
        let Some(addr) = server.tcp_addr() else {
            return fail("crabd serve has no address".into());
        };
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        // `crabd serve` listens on the configured port; the provider routes the port URL
        // only to a port that was exposed at create.
        if config.listen.ends_with(&format!(":{port_number}")) {
            *lock(&port.upstream) = Upstream::Up(addr);
        }
        let user = config.user.clone();
        self.with(&call.sandbox, |s| {
            s.prepared = Some(config);
            s.token = Some(token);
            s.stop = Some(stop);
        });
        let result = PrepareResult {
            serve_pid: std::process::id(),
            uid: user.as_ref().map_or(0, |u| u.uid),
            gid: user.as_ref().map_or(0, |u| u.gid),
        };
        CommandOutcome {
            exit_code: 0,
            stdout: format!("{}\n", serde_json::to_string(&result).unwrap_or_default()),
            stderr: String::new(),
        }
    }
}

/// Answer one connection to a port URL that does not lead to `crabd`.
async fn refuse(mut stream: TcpStream, status: u16, body: &str) {
    // Read the request first: an answer written over unread input can be lost to a reset.
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => head.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let answer = format!(
        "HTTP/1.1 {status} Fake\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Option<Vec<u8>> {
    let mut header = [0u8; HEADER_LEN];
    r.read_exact(&mut header).await.ok()?;
    let mut frame = vec![0u8; HEADER_LEN + parse_header(header).ok()?];
    frame[..HEADER_LEN].copy_from_slice(&header);
    r.read_exact(&mut frame[HEADER_LEN..]).await.ok()?;
    Some(frame)
}

/// One frame of a connection's start, with its guest path mapped into `root`. The second
/// value says whether the next frame is to be looked at too: only after `auth`.
fn remap_frame(frame: Vec<u8>, root: &Path) -> (Vec<u8>, bool) {
    let Ok(mut request) = serde_json::from_slice::<serde_json::Value>(&frame[HEADER_LEN..]) else {
        return (frame, false);
    };
    let key = match request["method"].as_str() {
        Some(METHOD_AUTH) => return (frame, true),
        Some(METHOD_WORKSPACE_IMPORT | METHOD_WORKSPACE_EXPORT) => "guest_path",
        Some(METHOD_PROCESS_OPEN) => "cwd",
        _ => return (frame, false),
    };
    let mapped = request["params"][key]
        .as_str()
        .and_then(|guest| guest_dir(root, Path::new(guest)));
    let Some(mapped) = mapped else {
        return (frame, false);
    };
    request["params"][key] = serde_json::json!(mapped);
    (encode_frame(&request).unwrap_or(frame), false)
}

/// Host to `crabd`: the frames up to the first request with their paths mapped, then bytes.
async fn remap_requests<R, W>(mut from: R, mut to: W, root: &Path)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let Some(frame) = read_frame(&mut from).await else {
            break;
        };
        let (frame, more) = remap_frame(frame, root);
        if to.write_all(&frame).await.is_err() || to.flush().await.is_err() {
            return;
        }
        if !more {
            let _ = tokio::io::copy(&mut from, &mut to).await;
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// The port URL of a sandbox with its own tree: the WebSocket ends here (`crabd`'s own
/// `accept` and `pump`), the first request of the connection gets its path mapped into
/// `root`, and a second WebSocket (the backend's connector) carries the bytes to `crabd`.
/// Dropping this future drops the socket without a close frame.
async fn remap_relay(stream: TcpStream, crabd: SocketAddr, root: &Path, ws: WsConfig) {
    let accepted =
        tokio::time::timeout(ws.handshake_timeout, sandcrab_guest::ws::accept(stream)).await;
    let Ok(Ok(socket)) = accepted else {
        return;
    };
    let Ok((near, far)) = UnixStream::pair() else {
        return;
    };
    let pump = sandcrab_guest::ws::pump(
        socket,
        far,
        ws,
        Arc::new(AtomicBool::new(true)),
        "fake port URL".to_owned(),
    );
    let relay = async move {
        let url = serde_json::from_value::<PortUrl>(serde_json::json!(format!("http://{crabd}")));
        let connector = url
            .ok()
            .zip(tls_config().ok())
            .and_then(|(url, tls)| WsConnector::new(&url, tls, WsTiming::default()).ok());
        let Some(connector) = connector else {
            return;
        };
        let Ok(upstream) = connector.connect().await else {
            return;
        };
        let (near_r, mut near_w) = near.into_split();
        let (mut up_r, up_w) = tokio::io::split(upstream);
        let answers = async {
            let _ = tokio::io::copy(&mut up_r, &mut near_w).await;
            let _ = near_w.shutdown().await;
        };
        tokio::join!(remap_requests(near_r, up_w, root), answers);
    };
    tokio::join!(pump, relay);
}

async fn serve_port(listener: TcpListener, port: Arc<Port>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let _ = stream.set_nodelay(true);
        port.accepted.fetch_add(1, Ordering::SeqCst);
        let upstream = if port.unreachable.load(Ordering::SeqCst) {
            Upstream::NotListening
        } else {
            *lock(&port.upstream)
        };
        let port_of_relay = Arc::clone(&port);
        let relay = tokio::spawn(async move {
            let port = port_of_relay;
            match upstream {
                Upstream::NotListening => refuse(stream, 502, "SANDBOX_NOT_LISTENING").await,
                Upstream::Stopped => refuse(stream, 410, "SANDBOX_STOPPED").await,
                Upstream::Up(addr) => match &port.root {
                    Some(root) => remap_relay(stream, addr, root, port.ws.clone()).await,
                    None => {
                        if let Ok(mut crabd) = TcpStream::connect(addr).await {
                            let _ = crabd.set_nodelay(true);
                            let _ = tokio::io::copy_bidirectional(&mut stream, &mut crabd).await;
                        }
                    }
                },
            }
        });
        let mut relays = lock(&port.relays);
        relays.retain(|r| !r.is_finished());
        relays.push(relay.abort_handle());
    }
}

#[async_trait]
impl GuestHost for CrabdGuest {
    async fn route_url(&self, sandbox: &str, port: u16) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("the fake guest binds 127.0.0.1");
        let addr = listener
            .local_addr()
            .expect("a bound listener has an address");
        let shared = Arc::new(Port {
            root: self.root_of(sandbox),
            ws: self.inner.settings.ws.clone(),
            upstream: Mutex::new(Upstream::NotListening),
            unreachable: AtomicBool::new(self.inner.born_unreachable.load(Ordering::SeqCst)),
            accepted: AtomicUsize::new(0),
            relays: Mutex::new(Vec::new()),
        });
        let accept = tokio::spawn(serve_port(listener, Arc::clone(&shared))).abort_handle();
        lock(&self.inner.sandboxes).insert(
            sandbox.to_owned(),
            Sandbox {
                port_number: port,
                port: shared,
                accept,
                files: BTreeMap::new(),
                prepared: None,
                token: None,
                sealed: Vec::new(),
                stop: None,
            },
        );
        format!("http://{addr}")
    }

    async fn write_files(&self, sandbox: &str, cwd: &str, tar_gz: &[u8]) -> Result<(), String> {
        let mut unpacked = Vec::new();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz));
        let entries = archive.entries().map_err(|e| format!("tar: {e}"))?;
        for entry in entries {
            let mut entry = entry.map_err(|e| format!("tar: {e}"))?;
            let path = entry
                .path()
                .map_err(|e| format!("tar: {e}"))?
                .to_string_lossy()
                .into_owned();
            if path.split('/').any(|part| part == "..") {
                return Err(format!(
                    "tar: {path}: Member name contains '..'\ntar: Exiting with failure status due to previous errors\n"
                ));
            }
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let mode = entry.header().mode().unwrap_or(0o644);
            let mut content = Vec::new();
            entry
                .read_to_end(&mut content)
                .map_err(|e| format!("tar: {e}"))?;
            let at = format!("{}/{path}", cwd.trim_end_matches('/'));
            unpacked.push((at, GuestFile { mode, content }));
        }
        self.with(sandbox, |s| s.files.extend(unpacked))
            .ok_or_else(|| "no such sandbox".to_owned())
    }

    async fn run(&self, call: &CommandCall) -> Result<CommandOutcome, String> {
        if !self.has_crabd(&call.sandbox, &call.command) {
            return Err(format!(
                "fork/exec {}: no such file or directory",
                call.command
            ));
        }
        let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["prepare", "--config", path] => Ok(self.prepare(call, path).await),
            ["seal", paths @ ..] if !paths.is_empty() => {
                if let Some(stderr) = lock(&self.inner.fail_seal).take() {
                    return Ok(CommandOutcome {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("crabd seal: {stderr}\n"),
                    });
                }
                if !self.is_root(call) {
                    return Ok(CommandOutcome {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: "crabd seal: Operation not permitted\n".into(),
                    });
                }
                self.with(&call.sandbox, |s| {
                    s.sealed.extend(paths.iter().map(|p| (*p).to_owned()));
                });
                Ok(CommandOutcome::default())
            }
            // The provider's exec API is for these two and nothing else.
            _ => Ok(CommandOutcome {
                exit_code: 2,
                stdout: String::new(),
                stderr: "usage: crabd prepare --config <file> | crabd seal <path>...\n".into(),
            }),
        }
    }

    async fn stopped(&self, sandbox: &str) {
        self.with(sandbox, |s| {
            *lock(&s.port.upstream) = Upstream::Stopped;
            if let Some(stop) = s.stop.take() {
                let _ = stop.send(());
            }
            // As at a session's end: a FIN and no close frame.
            s.port.cut();
        });
        // The sandbox's own tree goes with it.
        if let Some(tree) = self.root_of(sandbox) {
            let _ = std::fs::remove_dir_all(tree);
        }
    }
}
