//! [`WsConnector`]: the host side of `crabd serve --ws` on a sandbox's port URL (design §4).
//!
//! A WebSocket connection carries the same byte stream every other transport carries: binary
//! messages are chunks of it and their boundaries mean nothing. [`WsConnector`] implements
//! core's [`Connector`], so the `auth` frame ([`sandcrab_core::AuthConnector`] around it),
//! `hello`, the multiplexed client, process connections and the sync verbs run unchanged.
//!
//! | Part | Rule |
//! | --- | --- |
//! | Address | `wss://<host>/crabd` for the provider's `https://` port URL. Plain `ws://` only on loopback (the fake provider) |
//! | TLS | rustls with the `ring` provider named explicitly, the webpki roots, ALPN `http/1.1`. Never the process-default provider: it is not installed in every process that links this crate |
//! | Upgrade | Written here (as `crabd` writes its side): no subprotocol, no extension, no token in the URL or a header |
//! | Keep-alive | A ping every [`WsTiming::ping_interval`] (15 s). An idle connection is cut by the path after about 180 s without them. No frame for [`WsTiming::idle_timeout`] (45 s) ends the connection |
//! | Close | No half-close. When the caller ends its side, everything it wrote is sent, then a close frame; what the guest still sends is delivered until its close |
//! | Session end | The provider sends a TCP FIN without a close frame; the port URL then answers `502`, later `410`, to an upgrade. Both are a failed connect here, and the status probe of the backend says whether the session is gone |
//!
//! The port URL is a secret: `Debug` is redacted, and the host is removed from every error.
//! A proxy from the environment is not used for this connection.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use sandcrab_core::{BoxedStream, Connector};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message};

use crate::api::PortUrl;
use crate::error::{Result, VercelError};

/// The only path `crabd` upgrades.
pub const PATH: &str = "/crabd";
/// Size of the binary messages this side sends (`crabd` accepts up to 1 MiB).
pub const CHUNK: usize = 64 * 1024;
/// Largest message accepted from the guest (`crabd` sends 64 KiB chunks).
pub const MAX_MESSAGE: usize = 1024 * 1024;
/// Largest answer head of the upgrade.
const MAX_HEAD: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Bytes buffered between the caller and the pump, each way.
const PIPE: usize = 256 * 1024;

/// Timing of the WebSocket transport, the mirror of `crabd`'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WsTiming {
    /// TCP connect, TLS handshake and upgrade together.
    pub connect_timeout: Duration,
    /// A ping is sent this often. The guest answers it, so it also shows `crabd` is alive.
    pub ping_interval: Duration,
    /// The connection is dropped after this long without any frame from the guest.
    pub idle_timeout: Duration,
    /// How long to wait for the guest's close frame after sending ours.
    pub close_grace: Duration,
}

impl Default for WsTiming {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(45),
            close_grace: Duration::from_secs(5),
        }
    }
}

/// The TLS client configuration for port URLs: `ring`, named here, and the webpki roots.
///
/// Built once per backend. `ClientConfig::builder()` would look up the process-default
/// crypto provider and panic where none is installed (the first spike did).
pub fn tls_config() -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| VercelError::Config(format!("TLS client: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // An upgrade is HTTP/1.1; a proxy must not pick h2 for this connection.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Where a port URL points. Holds the secret host.
#[derive(Clone, PartialEq, Eq)]
struct Target {
    tls: bool,
    host: String,
    port: u16,
}

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Target(<redacted>)")
    }
}

impl Target {
    /// `https://host[:port][/]`, or `http://` on loopback. The error never holds the URL.
    fn parse(url: &PortUrl) -> Result<Self> {
        let bad = |why: &str| VercelError::Decode {
            op: "create",
            detail: format!("the port URL of the sandbox {why}"),
        };
        let raw = url.expose();
        let (tls, rest) = if let Some(rest) = raw.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(bad("is not an https:// URL"));
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty()
            || authority.contains(['/', '?', '#', '@'])
            || authority.contains(char::is_whitespace)
        {
            return Err(bad("is not a scheme and a host"));
        }
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, after) = v6.split_once(']').ok_or_else(|| bad("has a bad host"))?;
            let port = match after.strip_prefix(':') {
                Some(port) => port.parse().map_err(|_| bad("has a bad port"))?,
                None if after.is_empty() => default_port,
                None => return Err(bad("has a bad host")),
            };
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, port.parse().map_err(|_| bad("has a bad port"))?),
                None => (authority, default_port),
            }
        };
        if host.is_empty() || port == 0 {
            return Err(bad("has no host or port"));
        }
        if !tls {
            let loopback = host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback {
                return Err(bad("is plain http, which is accepted on loopback only"));
            }
        }
        Ok(Self {
            tls,
            host: host.to_owned(),
            port,
        })
    }

    /// The `Host` header.
    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.tls { 443 } else { 80 };
        if self.port == default_port {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// Opens WebSocket connections to `crabd` on one sandbox's port URL. See the
/// [module docs](self).
#[derive(Clone)]
pub struct WsConnector {
    target: Target,
    tls: Arc<ClientConfig>,
    timing: WsTiming,
}

impl fmt::Debug for WsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WsConnector(<port URL redacted>)")
    }
}

impl WsConnector {
    /// Makes no connection. `tls` is [`tls_config`], shared by the backend's connectors.
    pub fn new(url: &PortUrl, tls: Arc<ClientConfig>, timing: WsTiming) -> Result<Self> {
        Ok(Self {
            target: Target::parse(url)?,
            tls,
            timing,
        })
    }

    async fn open(&self) -> io::Result<BoxedStream> {
        let target = &self.target;
        let tcp = TcpStream::connect((target.host.as_str(), target.port)).await?;
        tcp.set_nodelay(true)?;
        let authority = target.authority();
        let ws = if target.tls {
            let name = ServerName::try_from(target.host.clone())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad TLS server name"))?;
            let tls = TlsConnector::from(Arc::clone(&self.tls))
                .connect(name, tcp)
                .await?;
            Pumped::start(upgrade(tls, &authority).await?, self.timing)
        } else {
            Pumped::start(upgrade(tcp, &authority).await?, self.timing)
        };
        Ok(ws)
    }
}

#[async_trait]
impl Connector for WsConnector {
    async fn connect(&self) -> io::Result<BoxedStream> {
        let opened = tokio::time::timeout(self.timing.connect_timeout, self.open()).await;
        let err = match opened {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => e,
            Err(_) => io::Error::new(
                io::ErrorKind::TimedOut,
                "connecting to the sandbox's port URL timed out",
            ),
        };
        // Whatever layer wrote the error (resolver, TLS), the host does not leave with it.
        let text = err.to_string().replace(&self.target.host, "[redacted]");
        Err(io::Error::new(err.kind(), text))
    }
}

fn random_key() -> io::Result<String> {
    let mut key = [0u8; 16];
    getrandom::fill(&mut key)
        .map_err(|e| io::Error::other(format!("OS random number generator failed: {e}")))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(key))
}

/// `Sec-WebSocket-Accept` for a `Sec-WebSocket-Key` (RFC 6455 section 4.2.2).
fn accept_key(key: &str) -> String {
    let mut sha = sha1_smol::Sha1::new();
    sha.update(key.as_bytes());
    sha.update(ACCEPT_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha.digest().bytes())
}

/// What a port URL says with a status other than `101`, as recorded (design §4).
fn refusal(status: u16) -> io::Error {
    let what = match status {
        410 => " (the sandbox has stopped)",
        502 => " (nothing listens on the port in the sandbox)",
        404 => " (not the crabd path, or no such sandbox)",
        _ => "",
    };
    // Never `PermissionDenied`: core reads that as a refused auth token and stops retrying.
    io::Error::new(
        io::ErrorKind::ConnectionRefused,
        format!("the sandbox's port URL answered HTTP {status} to the WebSocket upgrade{what}"),
    )
}

/// Send the HTTP/1.1 upgrade request and check the answer.
async fn upgrade<S>(mut stream: S, authority: &str) -> io::Result<WebSocketStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let key = random_key()?;
    let request = format!(
        "GET {PATH} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(1024);
    let head_len = loop {
        let scanned = buf.len().saturating_sub(3);
        if buf.len() >= MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the answer to the WebSocket upgrade is too long",
            ));
        }
        let mut chunk = [0u8; 1024];
        let room = (MAX_HEAD - buf.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..room]).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the connection closed during the WebSocket upgrade",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf[scanned..].windows(4).position(|w| w == b"\r\n\r\n") {
            break scanned + i + 4;
        }
    };
    check_answer(&buf[..head_len], &key)?;

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    // Bytes that followed the head in the same read already belong to the WebSocket.
    let rest = buf.split_off(head_len);
    Ok(WebSocketStream::from_partially_read(stream, rest, Role::Client, Some(config)).await)
}

fn check_answer(head: &[u8], key: &str) -> io::Result<()> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut response = httparse::Response::new(&mut headers);
    if !matches!(response.parse(head), Ok(httparse::Status::Complete(_))) {
        return Err(bad("the answer to the WebSocket upgrade is not HTTP"));
    }
    match response.code {
        Some(101) => {}
        Some(status) => return Err(refusal(status)),
        None => return Err(bad("the answer to the WebSocket upgrade has no status")),
    }
    let header = |name: &str| {
        response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(h.value).ok())
            .map(str::trim)
    };
    if !header("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket")) {
        return Err(bad("the answer does not upgrade to a WebSocket"));
    }
    if header("sec-websocket-accept") != Some(accept_key(key).as_str()) {
        return Err(bad("the answer has the wrong Sec-WebSocket-Accept"));
    }
    if header("sec-websocket-extensions").is_some() || header("sec-websocket-protocol").is_some() {
        return Err(bad(
            "the answer names an extension or a subprotocol that was not asked for",
        ));
    }
    Ok(())
}

/// A WebSocket seen as a byte stream: one end of a pipe whose other end [`pump`] copies to
/// and from the socket.
struct Pumped;

impl Pumped {
    fn start<S>(ws: WebSocketStream<S>, timing: WsTiming) -> BoxedStream
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (ours, theirs) = tokio::io::duplex(PIPE);
        tokio::spawn(pump(ws, theirs, timing));
        Box::new(ours)
    }
}

/// Copy between the WebSocket and `inner` until either side ends. When this returns both
/// are dropped: the caller reads end of stream and its writes fail.
async fn pump<S>(ws: WebSocketStream<S>, inner: DuplexStream, timing: WsTiming)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let (inner_r, inner_w) = tokio::io::split(inner);
    let inbound = inbound(&mut stream, inner_w, timing);
    let outbound = outbound(&mut sink, inner_r, timing);
    tokio::pin!(inbound, outbound);
    tokio::select! {
        // The guest's side ended: closed, cut, silent for too long, or it broke a rule.
        why = &mut inbound => tracing::debug!(why, "WebSocket to crabd ended"),
        sent = &mut outbound => match sent {
            // The caller is done and its bytes and our close frame are out. What the guest
            // still sends is delivered until its own close.
            Ok(()) => {
                let closed = tokio::time::timeout(timing.close_grace, &mut inbound).await;
                tracing::debug!(clean = closed.is_ok(), "WebSocket to crabd closed");
            }
            Err(e) => tracing::debug!(error = %e, "WebSocket write to crabd failed"),
        },
    }
}

/// Guest to caller. Returns why the guest's side ended.
async fn inbound<S>(
    stream: &mut SplitStream<WebSocketStream<S>>,
    inner: tokio::io::WriteHalf<DuplexStream>,
    timing: WsTiming,
) -> &'static str
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // `None` once the caller cannot take more, or the guest said it is done.
    let mut inner = Some(inner);
    loop {
        let message = match tokio::time::timeout(timing.idle_timeout, stream.next()).await {
            Err(_) => return "no frame within the idle timeout",
            Ok(None) => return "closed",
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed))) => return "closed",
            Ok(Some(Err(_))) => return "ended without a close frame, or a protocol error",
        };
        match message {
            Message::Binary(bytes) => {
                if let Some(w) = &mut inner
                    && w.write_all(&bytes).await.is_err()
                {
                    inner = None;
                }
            }
            // `crabd` never sends text; a stream with it is not ours to interpret.
            Message::Text(_) => return "a text message",
            // End of the guest's stream. The reply is written by the next read.
            Message::Close(_) => {
                if let Some(mut w) = inner.take() {
                    let _ = w.shutdown().await;
                }
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

/// Caller to guest, plus the pings and the close frame. `Ok` once a close frame is sent.
async fn outbound<S>(
    sink: &mut SplitSink<WebSocketStream<S>, Message>,
    mut inner: tokio::io::ReadHalf<DuplexStream>,
    timing: WsTiming,
) -> std::result::Result<(), WsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; CHUNK];
    let mut ping = tokio::time::interval_at(
        tokio::time::Instant::now() + timing.ping_interval,
        timing.ping_interval,
    );
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = ping.tick() => sink.send(Message::Ping(Bytes::new())).await?,
            read = inner.read(&mut buf) => match read {
                // `send` flushes, so every byte is on the socket before the close frame.
                Ok(n) if n > 0 => {
                    sink.send(Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await?;
                }
                // End of the caller's stream (it shut down or dropped its end): everything
                // it wrote has been read from the pipe by now.
                _ => break,
            },
        }
    }
    sink.send(Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    })))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> PortUrl {
        serde_json::from_value(serde_json::Value::String(s.to_owned())).unwrap()
    }

    #[test]
    fn port_urls_parse_and_plain_http_is_for_loopback_only() {
        let t = Target::parse(&url("https://sb-abc123.vercel.run")).unwrap();
        assert!(t.tls && t.host == "sb-abc123.vercel.run" && t.port == 443);
        assert_eq!(t.authority(), "sb-abc123.vercel.run");
        let t = Target::parse(&url("https://sb-abc123.vercel.run:8443/")).unwrap();
        assert_eq!(
            (t.port, t.authority().as_str()),
            (8443, "sb-abc123.vercel.run:8443")
        );
        let t = Target::parse(&url("http://127.0.0.1:4010")).unwrap();
        assert!(!t.tls && t.port == 4010);
        let t = Target::parse(&url("http://[::1]:4010")).unwrap();
        assert_eq!(
            (t.host.as_str(), t.authority().as_str()),
            ("::1", "[::1]:4010")
        );

        for bad in [
            "http://sb-secret.vercel.run",
            "ws://127.0.0.1:1",
            "https://",
            "https://sb-secret.vercel.run/path",
            "https://user@sb-secret.vercel.run",
            "https://sb-secret.vercel.run:0",
            "https://sb-secret.vercel.run:port",
            "sb-secret.vercel.run",
        ] {
            let err = Target::parse(&url(bad)).unwrap_err().to_string();
            assert!(!err.contains("sb-secret"), "{err}");
        }
    }

    #[test]
    fn tls_config_builds_without_a_process_default_provider() {
        // Would panic with `ClientConfig::builder()` in a process that installed none.
        let config = tls_config().unwrap();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn debug_shows_no_host() {
        let c = WsConnector::new(
            &url("https://sb-secret.vercel.run"),
            tls_config().unwrap(),
            WsTiming::default(),
        )
        .unwrap();
        assert!(!format!("{c:?}").contains("sb-secret"));
    }

    #[test]
    fn upgrade_answers_are_checked() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        // RFC 6455 section 1.3.
        assert_eq!(accept_key(key), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let ok = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        );
        check_answer(ok.as_bytes(), key).unwrap();
        let wrong = ok.replace("s3pP", "XXXX");
        assert!(check_answer(wrong.as_bytes(), key).is_err());
        for (status, word) in [(410, "stopped"), (502, "nothing listens"), (403, "403")] {
            let head = format!("HTTP/1.1 {status} Nope\r\nContent-Length: 0\r\n\r\n");
            let err = check_answer(head.as_bytes(), key).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
            assert!(err.to_string().contains(word), "{err}");
        }
        assert!(check_answer(b"garbage\r\n\r\n", key).is_err());
    }
}
