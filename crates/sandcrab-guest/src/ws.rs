//! The WebSocket transport of `crabd serve --ws` (cloud sandboxes behind a provider's port URL).
//!
//! A WebSocket connection carries the same byte stream every other transport carries. Binary
//! messages are chunks of that stream; message boundaries mean nothing. So the `auth` frame,
//! the multiplexer, `tunnel.open` and `process.open` run unchanged.
//!
//! # Shape
//!
//! [`accept`] answers the HTTP/1.1 upgrade. [`pump`] then copies between the WebSocket and one
//! end of a Unix socket pair; the server serves the other end like any accepted Unix
//! connection. A socket pair, not an in-process adapter, because `process.open` hands the
//! connection's file descriptor to `crabd supervise`: the supervisor writes plain bytes to its
//! end and the pump in `crabd serve` frames them.
//!
//! # Rules
//!
//! - Upgrade on path [`PATH`] only; anything else is `404`. The request head is at most
//!   [`MAX_HEAD`] bytes. The caller bounds the time ([`WsConfig::handshake_timeout`]) and
//!   counts the upgrade in the pre-auth budget.
//! - No subprotocol, no extension. The token is never in the URL or a header: it travels in
//!   the `auth` frame, the first bytes of the stream.
//! - A text message closes with 1003, a message over [`MAX_MESSAGE`] with 1009.
//! - A ping every [`WsConfig::ping_interval`]. No message for [`WsConfig::idle_timeout`]
//!   closes the connection (1008).
//! - No half-close. When the inner side ends its output, everything it wrote is sent, then a
//!   close frame (1000), and the pump waits up to [`WsConfig::close_grace`] for the peer's
//!   close before it drops the socket. A close frame from the peer is end of stream for the
//!   inner side. A connection that ends without a close frame also ends the inner stream; the
//!   pump logs the difference, the inner side cannot see it.
//! - A peer that has not authenticated gets no grace: when the server drops the inner side,
//!   the socket is closed at once, so the pre-auth budget also bounds the sockets.
//! - No TLS here. It ends at the provider's proxy.

use std::{
    fmt, io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base64::Engine;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::oneshot,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Bytes, Error as WsError, Message,
        error::ProtocolError as WsProtocolError,
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};
use tracing::debug;

/// The only path that is upgraded.
pub const PATH: &str = "/crabd";
/// Largest request head (request line and headers) of the upgrade.
pub const MAX_HEAD: usize = 8 * 1024;
/// Largest message accepted from the peer.
pub const MAX_MESSAGE: usize = 1024 * 1024;
/// Size of the binary messages this side sends.
pub const CHUNK: usize = 64 * 1024;

const MAX_HEADERS: usize = 64;
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// After a close that may leave unread input behind: how long to read it away, so the kernel
/// does not answer it with a reset that could overtake the close frame.
const LINGER: Duration = Duration::from_secs(1);

/// Timing of the WebSocket transport.
#[derive(Debug, Clone)]
pub struct WsConfig {
    /// Time for the HTTP upgrade, from accept to the `101` answer.
    pub handshake_timeout: Duration,
    /// A ping is sent this often.
    pub ping_interval: Duration,
    /// The connection is closed after this long without any message from the peer.
    pub idle_timeout: Duration,
    /// How long to wait for the peer's close frame after sending ours.
    pub close_grace: Duration,
}

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            ping_interval: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(45),
            close_grace: Duration::from_secs(5),
        }
    }
}

/// Why an upgrade did not happen.
#[derive(Debug)]
pub enum HandshakeError {
    /// The request was answered with this HTTP status.
    Refused { status: u16, why: &'static str },
    /// The connection failed or ended first.
    Io(io::Error),
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { status, why } => write!(f, "{status}: {why}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for HandshakeError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Answer the HTTP/1.1 upgrade request on a fresh connection.
///
/// A request that is not a WebSocket upgrade for [`PATH`] gets a plain HTTP error and
/// [`HandshakeError::Refused`]. Not bounded in time: the caller sets the deadline.
pub async fn accept<S>(mut stream: S) -> Result<WebSocketStream<S>, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    let head_len = loop {
        let scanned = buf.len().saturating_sub(3);
        if buf.len() >= MAX_HEAD {
            return refuse(&mut stream, 431, "request head over 8 KiB").await;
        }
        let mut chunk = [0u8; 1024];
        let room = (MAX_HEAD - buf.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..room]).await?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf[scanned..].windows(4).position(|w| w == b"\r\n\r\n") {
            break scanned + i + 4;
        }
    };

    let key = match check_request(&buf[..head_len]) {
        Ok(key) => key,
        Err((status, why)) => return refuse(&mut stream, status, why).await,
    };
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(&key)
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    // Bytes that followed the head in the same read already belong to the WebSocket.
    let rest = buf.split_off(head_len);
    Ok(WebSocketStream::from_partially_read(stream, rest, Role::Server, Some(config)).await)
}

/// Check the request head; the `Sec-WebSocket-Key` on success, else the status to answer.
fn check_request(head: &[u8]) -> Result<String, (u16, &'static str)> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    if !matches!(req.parse(head), Ok(httparse::Status::Complete(_))) {
        return Err((400, "malformed request"));
    }
    if req.path != Some(PATH) {
        return Err((404, "unknown path"));
    }
    if req.method != Some("GET") {
        return Err((405, "method is not GET"));
    }
    if req.version != Some(1) {
        return Err((400, "not HTTP/1.1"));
    }
    let header = |name: &str| {
        req.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(h.value).ok())
            .map(str::trim)
    };
    let has_token = |name: &str, token: &str| {
        header(name).is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    };
    if !has_token("upgrade", "websocket") || !has_token("connection", "upgrade") {
        return Err((400, "not a WebSocket upgrade"));
    }
    if header("sec-websocket-version") != Some("13") {
        return Err((426, "WebSocket version is not 13"));
    }
    // 16 random bytes in base64, as RFC 6455 section 4.1 requires.
    let key = header("sec-websocket-key").unwrap_or_default();
    let decoded = base64::engine::general_purpose::STANDARD.decode(key);
    if !decoded.is_ok_and(|k| k.len() == 16) {
        return Err((400, "bad Sec-WebSocket-Key"));
    }
    Ok(key.to_owned())
}

/// `Sec-WebSocket-Accept` for a `Sec-WebSocket-Key` (RFC 6455 section 4.2.2).
#[must_use]
pub fn accept_key(key: &str) -> String {
    let mut sha = sha1_smol::Sha1::new();
    sha.update(key.as_bytes());
    sha.update(ACCEPT_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha.digest().bytes())
}

async fn refuse<S, T>(stream: &mut S, status: u16, why: &'static str) -> Result<T, HandshakeError>
where
    S: AsyncWrite + Unpin,
{
    let reason = match status {
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        426 => "Upgrade Required",
        _ => "Request Header Fields Too Large",
    };
    let extra = if status == 426 {
        "Sec-WebSocket-Version: 13\r\n"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n{extra}Connection: close\r\nContent-Length: 0\r\n\r\n"
    );
    // Best effort: the refusal stands whether or not the peer reads the answer.
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    Err(HandshakeError::Refused { status, why })
}

/// How the peer's side of a connection ended.
#[derive(Debug)]
enum End {
    /// Close frame from the peer, or the socket closed after ours.
    Closed,
    /// The peer broke a rule; it is told with this close frame.
    Violation(CloseCode, &'static str),
    /// The connection ended without a close frame.
    Reset(String),
}

/// Copy between an upgraded WebSocket and `inner` until either side ends (see the module
/// docs). `trusted` says whether the peer has authenticated; the server sets it.
pub async fn pump<S>(
    ws: WebSocketStream<S>,
    inner: UnixStream,
    cfg: WsConfig,
    trusted: Arc<AtomicBool>,
    peer: String,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let (inner_r, inner_w) = inner.into_split();
    let (close_tx, close_rx) = oneshot::channel();
    let linger = {
        let inbound = inbound(&mut stream, inner_w, &cfg);
        let outbound = outbound(&mut sink, inner_r, close_rx, &cfg);
        tokio::pin!(inbound, outbound);
        tokio::select! {
            end = &mut inbound => match end {
                End::Closed => {
                    debug!(%peer, "WebSocket closed by the peer");
                    false
                }
                End::Reset(why) => {
                    debug!(%peer, %why, "WebSocket ended without a close frame");
                    false
                }
                End::Violation(code, why) => {
                    debug!(%peer, why, "closing WebSocket");
                    let _ = close_tx.send((code, why));
                    let _ = tokio::time::timeout(cfg.close_grace, &mut outbound).await;
                    true
                }
            },
            sent = &mut outbound => match sent {
                // The inner side is done and all of its bytes and our close frame are out.
                Ok(()) if trusted.load(Ordering::Relaxed) => {
                    let closed = tokio::time::timeout(cfg.close_grace, &mut inbound).await;
                    debug!(%peer, clean = matches!(closed, Ok(End::Closed)), "WebSocket closed");
                    !matches!(closed, Ok(End::Closed))
                }
                Ok(()) => false,
                Err(e) => {
                    debug!(%peer, error = %e, "WebSocket write failed");
                    false
                }
            },
        }
    };
    if linger
        && trusted.load(Ordering::Relaxed)
        && let Ok(mut ws) = sink.reunite(stream)
    {
        let raw = ws.get_mut();
        let _ = tokio::time::timeout(LINGER, async {
            let _ = raw.shutdown().await;
            let mut scratch = [0u8; 4096];
            while matches!(raw.read(&mut scratch).await, Ok(n) if n > 0) {}
        })
        .await;
    }
}

/// Peer to inner side. Ends when the peer's side of the WebSocket ends.
async fn inbound<S>(
    stream: &mut SplitStream<WebSocketStream<S>>,
    inner: OwnedWriteHalf,
    cfg: &WsConfig,
) -> End
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // `None` once the inner side cannot take more: dropping the half ends its input.
    let mut inner = Some(inner);
    loop {
        let msg = match tokio::time::timeout(cfg.idle_timeout, stream.next()).await {
            Err(_) => return End::Violation(CloseCode::Policy, "idle"),
            Ok(None) => return End::Closed,
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(WsError::Capacity(_)))) => {
                return End::Violation(CloseCode::Size, "message over 1 MiB");
            }
            Ok(Some(Err(e @ WsError::Protocol(WsProtocolError::ResetWithoutClosingHandshake)))) => {
                return End::Reset(e.to_string());
            }
            Ok(Some(Err(WsError::Protocol(_) | WsError::Utf8(_)))) => {
                return End::Violation(CloseCode::Protocol, "protocol error");
            }
            Ok(Some(Err(e))) => return End::Reset(e.to_string()),
        };
        match msg {
            Message::Binary(bytes) => {
                if let Some(w) = &mut inner
                    && w.write_all(&bytes).await.is_err()
                {
                    // The inner side is gone; the outbound half is closing. Keep reading so
                    // the peer's close frame is seen.
                    inner = None;
                }
            }
            Message::Text(_) => return End::Violation(CloseCode::Unsupported, "text message"),
            // The reply to a close or a ping is written by the next read.
            Message::Close(_) => inner = None,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

/// Inner side to peer, plus pings and the close frame. `Ok` once a close frame is sent.
async fn outbound<S>(
    sink: &mut SplitSink<WebSocketStream<S>, Message>,
    mut inner: OwnedReadHalf,
    mut close: oneshot::Receiver<(CloseCode, &'static str)>,
    cfg: &WsConfig,
) -> Result<(), WsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; CHUNK];
    let mut ping = tokio::time::interval_at(
        tokio::time::Instant::now() + cfg.ping_interval,
        cfg.ping_interval,
    );
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (code, reason) = loop {
        tokio::select! {
            biased;
            told = &mut close => match told {
                Ok(why) => break why,
                Err(_) => return Ok(()),
            },
            _ = ping.tick() => sink.send(Message::Ping(Bytes::new())).await?,
            read = inner.read(&mut buf) => match read {
                // `send` flushes, so every byte is on the socket before the close frame.
                Ok(n) if n > 0 => {
                    sink.send(Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await?;
                }
                _ => break (CloseCode::Normal, ""),
            },
        }
    };
    sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

    fn request(path: &str, extra: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: sandbox.example\r\nUpgrade: websocket\r\n\
             Connection: keep-alive, Upgrade\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {KEY}\r\n{extra}\r\n"
        )
    }

    /// Send `request` to [`accept`]; the HTTP answer and the outcome.
    async fn handshake(request: &[u8]) -> (String, Result<(), HandshakeError>) {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        client.write_all(request).await.unwrap();
        let outcome = accept(server).await.map(drop);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        (String::from_utf8(answer).unwrap(), outcome)
    }

    fn status_of(outcome: &Result<(), HandshakeError>) -> u16 {
        match outcome {
            Err(HandshakeError::Refused { status, .. }) => *status,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(accept_key(KEY), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[tokio::test]
    async fn upgrade_on_the_crabd_path() {
        let (answer, outcome) = handshake(request("/crabd", "").as_bytes()).await;
        outcome.unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "{answer}"
        );
        assert!(
            answer.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
            "{answer}"
        );
        assert!(
            !answer
                .to_ascii_lowercase()
                .contains("sec-websocket-protocol")
        );
    }

    #[tokio::test]
    async fn any_other_path_is_404() {
        for path in ["/", "/crabd/", "/crabd?token=x", "/CRABD", "/other", "*"] {
            let (answer, outcome) = handshake(request(path, "").as_bytes()).await;
            assert_eq!(status_of(&outcome), 404, "{path}");
            assert!(answer.starts_with("HTTP/1.1 404 Not Found\r\n"), "{answer}");
        }
    }

    #[tokio::test]
    async fn requests_that_are_not_an_upgrade_are_refused() {
        let plain = "GET /crabd HTTP/1.1\r\nHost: x\r\n\r\n".to_owned();
        let post = request("/crabd", "").replacen("GET", "POST", 1);
        let v8 = request("/crabd", "").replace("Version: 13", "Version: 8");
        let no_key = request("/crabd", "").replace(KEY, "");
        let short_key = request("/crabd", "").replace(KEY, "c2hvcnQ=");
        let http10 = request("/crabd", "").replace("HTTP/1.1", "HTTP/1.0");
        for (req, status) in [
            (plain, 400),
            (post, 405),
            (v8, 426),
            (no_key, 400),
            (short_key, 400),
            (http10, 400),
            ("garbage\r\n\r\n".to_owned(), 400),
        ] {
            let (answer, outcome) = handshake(req.as_bytes()).await;
            assert_eq!(status_of(&outcome), status, "{req}");
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{answer}"
            );
            assert!(answer.contains("Connection: close\r\n"), "{answer}");
        }
    }

    #[tokio::test]
    async fn a_head_over_8_kib_is_refused() {
        let filler = format!("X-Filler: {}\r\n", "a".repeat(MAX_HEAD));
        let (answer, outcome) = handshake(request("/crabd", &filler).as_bytes()).await;
        assert_eq!(status_of(&outcome), 431);
        assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
        // A head just under the limit still upgrades.
        let room = MAX_HEAD - request("/crabd", "").len() - "X-Filler: \r\n".len();
        let filler = format!("X-Filler: {}\r\n", "a".repeat(room));
        let req = request("/crabd", &filler);
        assert_eq!(req.len(), MAX_HEAD);
        handshake(req.as_bytes()).await.1.unwrap();
    }

    #[tokio::test]
    async fn a_head_that_never_ends_is_an_error_at_eof() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(b"GET /crabd HTTP/1.1\r\n").await.unwrap();
        client.shutdown().await.unwrap();
        assert!(matches!(accept(server).await, Err(HandshakeError::Io(_))));
    }

    // -- pump ---------------------------------------------------------------------------------

    type Client = WebSocketStream<DuplexStream>;

    fn fast() -> WsConfig {
        WsConfig {
            handshake_timeout: Duration::from_secs(5),
            ping_interval: Duration::from_millis(100),
            idle_timeout: Duration::from_millis(400),
            close_grace: Duration::from_secs(2),
        }
    }

    /// A client WebSocket, the inner end the server would serve, and the pump's task. The
    /// upgrade request is written one byte at a time, and `early` right behind it.
    async fn start_with(
        cfg: WsConfig,
        trusted: bool,
        early: &[u8],
    ) -> (Client, UnixStream, tokio::task::JoinHandle<()>) {
        let (mut client, server) = tokio::io::duplex(256 * 1024);
        let accepting = tokio::spawn(accept(server));
        for b in request("/crabd", "").as_bytes() {
            client.write_all(std::slice::from_ref(b)).await.unwrap();
        }
        client.write_all(early).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(client.read_u8().await.unwrap());
        }
        let ws = accepting.await.unwrap().unwrap();
        let (inner, outer) = UnixStream::pair().unwrap();
        let task = tokio::spawn(pump(
            ws,
            outer,
            cfg,
            Arc::new(AtomicBool::new(trusted)),
            "test".into(),
        ));
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        (client, inner, task)
    }

    async fn start(cfg: WsConfig) -> (Client, UnixStream, tokio::task::JoinHandle<()>) {
        start_with(cfg, true, b"").await
    }

    /// The next message that is not a ping or a pong.
    async fn next_data<C>(client: &mut C) -> Option<Message>
    where
        C: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
    {
        loop {
            match client.next().await? {
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(m) => return Some(m),
                Err(e) => panic!("client read failed: {e}"),
            }
        }
    }

    async fn expect_close<C>(client: &mut C, code: CloseCode)
    where
        C: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
    {
        let msg = tokio::time::timeout(Duration::from_secs(5), next_data(client))
            .await
            .expect("a close frame in time");
        match msg {
            Some(Message::Close(Some(frame))) => assert_eq!(frame.code, code, "{frame:?}"),
            other => panic!("expected close {code:?}, got {other:?}"),
        }
    }

    async fn assert_inner_eof(inner: &mut UnixStream) {
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), inner.read(&mut buf))
            .await
            .expect("inner end of stream in time");
        assert!(matches!(n, Ok(0) | Err(_)), "{n:?}");
    }

    #[tokio::test]
    async fn message_boundaries_mean_nothing() {
        let (mut client, mut inner, _task) = start(fast()).await;
        // One logical write split over three messages, one of them empty.
        for part in [&b"hel"[..], b"", b"lo wor", b"ld"] {
            client.send(Message::binary(part.to_vec())).await.unwrap();
        }
        let mut got = [0u8; 11];
        inner.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello world");

        // 200 KiB written at once arrives as several messages of at most CHUNK bytes.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        inner.write_all(&data).await.unwrap();
        let mut back = Vec::new();
        while back.len() < data.len() {
            match next_data(&mut client).await {
                Some(Message::Binary(b)) => {
                    assert!(b.len() <= CHUNK);
                    back.extend_from_slice(&b);
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(back == data);
    }

    #[tokio::test]
    async fn bytes_sent_with_the_upgrade_request_are_not_lost() {
        // A masked binary frame "hi", in the same writes as the request head.
        let early = [0x82, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2];
        let (_client, mut inner, _task) = start_with(fast(), true, &early).await;
        let mut got = [0u8; 2];
        inner.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hi");
    }

    #[tokio::test]
    async fn a_text_message_closes_with_1003() {
        let (mut client, mut inner, task) = start(fast()).await;
        client.send(Message::text("hello")).await.unwrap();
        expect_close(&mut client, CloseCode::Unsupported).await;
        assert_inner_eof(&mut inner).await;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pump ends")
            .unwrap();
    }

    #[tokio::test]
    async fn a_message_over_1_mib_closes_with_1009() {
        let (client, mut inner, _task) = start(fast()).await;
        let (mut tx, mut rx) = client.split();
        // Exactly the limit passes.
        tx.send(Message::binary(vec![7u8; MAX_MESSAGE]))
            .await
            .unwrap();
        let mut got = vec![0u8; MAX_MESSAGE];
        inner.read_exact(&mut got).await.unwrap();
        assert!(got.iter().all(|&b| b == 7));
        // One byte more does not, and none of it reaches the inner side. The send may block
        // or fail: the pump stops reading at the frame header.
        tokio::spawn(async move {
            let _ = tx.send(Message::binary(vec![9u8; MAX_MESSAGE + 1])).await;
            tx
        });
        expect_close(&mut rx, CloseCode::Size).await;
        assert_inner_eof(&mut inner).await;
    }

    #[tokio::test]
    async fn a_message_over_1_mib_in_fragments_closes_with_1009() {
        use tokio_tungstenite::tungstenite::protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        };
        let (client, mut inner, _task) = start(fast()).await;
        let (mut tx, mut rx) = client.split();
        tokio::spawn(async move {
            let part = vec![1u8; 300 * 1024];
            for i in 0..4 {
                let op = if i == 0 {
                    OpCode::Data(Data::Binary)
                } else {
                    OpCode::Data(Data::Continue)
                };
                let frame = Frame::message(part.clone(), op, i == 3);
                if tx.send(Message::Frame(frame)).await.is_err() {
                    break;
                }
            }
            tx
        });
        expect_close(&mut rx, CloseCode::Size).await;
        assert_inner_eof(&mut inner).await;
    }

    #[tokio::test]
    async fn a_silent_peer_is_closed_after_the_idle_timeout() {
        let (client, mut inner, task) = start(fast()).await;
        // The client never reads, so it answers no ping and sends nothing.
        let started = tokio::time::Instant::now();
        assert_inner_eof(&mut inner).await;
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(350) && waited < Duration::from_secs(3),
            "{waited:?}"
        );
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pump ends")
            .unwrap();
        // What the pump sent, read as raw bytes (a WebSocket client would try to answer the
        // pings of a pump that is gone): empty pings, then close 1008 "idle".
        let mut client = client;
        let mut raw = Vec::new();
        client.get_mut().read_to_end(&mut raw).await.unwrap();
        let pings = raw.chunks(2).take_while(|c| *c == [0x89, 0x00]).count();
        assert!(pings >= 2, "{pings} pings: {raw:?}");
        assert_eq!(
            &raw[2 * pings..],
            [&[0x88, 6, 0x03, 0xf0][..], b"idle"].concat(),
            "{raw:?}"
        );
    }

    #[tokio::test]
    async fn a_peer_that_answers_pings_stays_open() {
        let (mut client, mut inner, task) = start(fast()).await;
        // Reading answers pings; no data for four idle timeouts.
        let quiet = tokio::time::timeout(Duration::from_millis(1600), next_data(&mut client)).await;
        assert!(quiet.is_err(), "{quiet:?}");
        assert!(!task.is_finished());
        client.send(Message::binary(b"x".to_vec())).await.unwrap();
        assert_eq!(inner.read_u8().await.unwrap(), b'x');
    }

    /// The spike lost the tail of a stream when one side closed: the socket was destroyed
    /// before pending data was sent. Here the inner side writes 8 MiB and closes at once, and
    /// a slow reader still gets every byte, then the close frame.
    #[tokio::test]
    async fn close_sends_everything_written_before_it() {
        let (mut client, mut inner, task) = start(fast()).await;
        let data: Vec<u8> = (0..8 * 1024 * 1024u32).map(|i| (i % 249) as u8).collect();
        let expected = data.clone();
        tokio::spawn(async move {
            inner.write_all(&data).await.unwrap();
            // Dropped here: closed with megabytes still in flight.
        });
        let mut got = Vec::with_capacity(expected.len());
        let close = loop {
            match next_data(&mut client).await {
                Some(Message::Binary(b)) => {
                    got.extend_from_slice(&b);
                    if got.len() % (1024 * 1024) < b.len() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                other => break other,
            }
        };
        assert_eq!(got.len(), expected.len());
        assert!(got == expected);
        assert!(
            matches!(&close, Some(Message::Close(Some(f))) if f.code == CloseCode::Normal),
            "{close:?}"
        );
        // The client's close reply (sent by its next read) lets the pump end at once.
        assert!(client.next().await.is_none());
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("pump ends on the peer's close, not on the grace")
            .unwrap();
    }

    #[tokio::test]
    async fn a_close_from_the_peer_ends_the_inner_stream() {
        let (mut client, mut inner, task) = start(fast()).await;
        client
            .send(Message::binary(b"last".to_vec()))
            .await
            .unwrap();
        client.close(None).await.unwrap();
        let mut got = Vec::new();
        inner.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"last");
        // The close is answered.
        assert!(matches!(
            next_data(&mut client).await,
            Some(Message::Close(_))
        ));
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pump ends")
            .unwrap();
    }

    #[tokio::test]
    async fn a_dropped_socket_ends_the_inner_stream() {
        let (client, mut inner, task) = start(fast()).await;
        drop(client);
        assert_inner_eof(&mut inner).await;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pump ends")
            .unwrap();
    }

    #[tokio::test]
    async fn an_unauthenticated_peer_gets_no_grace() {
        let cfg = WsConfig {
            close_grace: Duration::from_secs(30),
            ..fast()
        };
        // The client never reads, so it never answers the close frame.
        let (_client, mut inner, task) = start_with(cfg.clone(), false, b"").await;
        inner.write_all(b"refused").await.unwrap();
        drop(inner);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("no grace before authentication")
            .unwrap();

        // An authenticated one is waited for.
        let (_client, inner, task) = start_with(cfg, true, b"").await;
        drop(inner);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!task.is_finished());
        task.abort();
    }
}
