//! `crabd serve --ws` end to end: an in-process server on a loopback WebSocket listener, a
//! client that speaks the unchanged byte protocol through it (auth, tools, a tunnel, a
//! supervised process), and the transport's own rules (path, message kinds and sizes,
//! keep-alive, the pre-auth budget, close). Plus the built binary.
//!
//! Every test name starts with `ws_`, so `cargo test -p sandcrab-guest ws` selects them.

mod common;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use sandcrab_guest::{AuthConfig, ListenAddr, Server, ServerConfig, ToolContext, codec, ws};
use sandcrab_protocol::{
    AUTH_TOKEN_BYTES, AuthToken, PROTOCOL_VERSION, ProcessExit, ProcessOpenParams, RecordChannel,
    RecordDecoder, RecordKind, ResponsePayload, RpcRequest, RpcResponse, StdinMode,
    TunnelOpenParams, codes, encode_record,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixStream},
    sync::oneshot,
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

const CRABD: &str = env!("CARGO_BIN_EXE_crabd");

struct WsServer {
    dir: TempDir,
    addr: SocketAddr,
    token: AuthToken,
    stop: Option<oneshot::Sender<()>>,
    handle: JoinHandle<std::io::Result<()>>,
}

impl WsServer {
    async fn start(tweak: impl FnOnce(&mut ServerConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let token = AuthToken::from_bytes(&[0x5a; AUTH_TOKEN_BYTES]);
        let mut config = ServerConfig::new(ListenAddr::Ws("127.0.0.1:0".into()));
        config.auth = Some(AuthConfig::new(token.clone()));
        config.shutdown_grace = Duration::from_millis(500);
        config.supervisor.exe = CRABD.into();
        tweak(&mut config);
        let server = Server::bind(config, Arc::new(ToolContext::new(dir.path())))
            .await
            .unwrap();
        let addr = server.tcp_addr().unwrap();
        assert_eq!(server.endpoint(), format!("ws://{addr}/crabd"));
        let (tx, rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            dir,
            addr,
            token,
            stop: Some(tx),
            handle,
        }
    }

    async fn connect(&self) -> UnixStream {
        common::connect(self.addr, &self.token).await
    }

    async fn shutdown(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.handle)
            .await
            .expect("server stops")
            .unwrap()
            .unwrap();
    }
}

fn req(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": params })
}

async fn send<S: AsyncWriteExt + Unpin>(s: &mut S, msg: &Value) {
    codec::write_frame(s, msg).await.unwrap();
}

async fn recv<S: tokio::io::AsyncRead + Unpin>(s: &mut S) -> Value {
    let payload = tokio::time::timeout(Duration::from_secs(10), codec::read_frame(s))
        .await
        .expect("response in time")
        .unwrap()
        .expect("a frame, not EOF");
    let _: RpcResponse = serde_json::from_slice(&payload).unwrap();
    serde_json::from_slice(&payload).unwrap()
}

fn error_code(resp: &Value) -> i64 {
    resp["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected error, got {resp}"))
}

async fn assert_closed<S: tokio::io::AsyncRead + Unpin>(s: &mut S, within: Duration) {
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(within, s.read(&mut buf))
        .await
        .expect("closed in time");
    assert!(
        matches!(n, Ok(0) | Err(_)),
        "expected a closed stream: {n:?}"
    );
}

/// The next message that is not a ping or a pong.
async fn next_data(ws: &mut (impl StreamExt<Item = WsItem> + Unpin)) -> Option<Message> {
    loop {
        match ws.next().await? {
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(m) => return Some(m),
            Err(e) => panic!("client read failed: {e}"),
        }
    }
}

type WsItem = Result<Message, tokio_tungstenite::tungstenite::Error>;

/// The next message that is not data must be a close frame with `code`. Binary messages are
/// skipped: before authentication the `UNAUTHORIZED` frame may come first.
async fn expect_close(ws: &mut (impl StreamExt<Item = WsItem> + Unpin), code: CloseCode) {
    let msg = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match next_data(ws).await {
                Some(Message::Binary(_)) => {}
                other => break other,
            }
        }
    })
    .await
    .expect("a close frame in time");
    match msg {
        Some(Message::Close(Some(frame))) => assert_eq!(frame.code, code, "{frame:?}"),
        other => panic!("expected close {code:?}, got {other:?}"),
    }
}

// ---- start ----------------------------------------------------------------------------------

#[tokio::test]
async fn ws_bind_is_refused_without_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let config = ServerConfig::new(ListenAddr::Ws("127.0.0.1:0".into()));
    let Err(e) = Server::bind(config, Arc::new(ToolContext::new(dir.path()))).await else {
        panic!("bound a WebSocket listener without a token");
    };
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("auth token"), "{e}");
}

#[test]
fn ws_binary_refuses_to_start_without_a_token_file() {
    let out = std::process::Command::new(CRABD)
        .args(["serve", "--ws", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--ws needs --auth-token-file"), "{stderr}");
    assert!(!stderr.contains("listening"), "{stderr}");

    // `--ws` is a transport like the others: exactly one.
    let two = std::process::Command::new(CRABD)
        .args(["serve", "--ws", "127.0.0.1:0", "--tcp", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert_eq!(two.status.code(), Some(2));
}

#[tokio::test]
async fn ws_binary_serves_and_exits_cleanly_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let token = AuthToken::from_bytes(&[0x17; AUTH_TOKEN_BYTES]);
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, token.expose()).unwrap();
    let mut child = tokio::process::Command::new(CRABD)
        .args(["serve", "--ws", "127.0.0.1:0", "--auth-token-file"])
        .arg(&token_file)
        .arg("--default-cwd")
        .arg(dir.path())
        .env("RUST_LOG", "info")
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // The port is in the "crabd listening" line: endpoint=ws://127.0.0.1:<port>/crabd
    let mut lines = tokio::io::BufReader::new(child.stderr.take().unwrap()).lines();
    let addr: SocketAddr = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("crabd came up");
            if let Some(rest) = line.split("endpoint=ws://").nth(1) {
                break rest.split("/crabd").next().unwrap().parse().unwrap();
            }
        }
    })
    .await
    .expect("the listening line in time");
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    assert!(!token_file.exists(), "token file removed after it is read");

    let mut c = common::connect(addr, &token).await;
    send(&mut c, &req(1, "hello", json!({}))).await;
    assert_eq!(
        recv(&mut c).await["result"]["protocol_version"],
        PROTOCOL_VERSION
    );
    send(
        &mut c,
        &req(2, "bash", json!({ "command": "echo over-ws" })),
    )
    .await;
    assert_eq!(recv(&mut c).await["result"]["stdout"], "over-ws\n");

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "exit status {status:?}");
    assert_closed(&mut c, Duration::from_secs(5)).await;
}

// ---- upgrade --------------------------------------------------------------------------------

#[tokio::test]
async fn ws_only_the_crabd_path_is_upgraded() {
    let srv = WsServer::start(|_| {}).await;
    for path in ["/", "/crabd/", "/other", "/crabd?token=abc"] {
        let answer = common::upgrade(srv.addr, path).await.expect_err(path);
        assert!(answer.starts_with("HTTP/1.1 404 Not Found\r\n"), "{answer}");
    }
    // A plain HTTP request to the right path is not served either.
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    tcp.write_all(b"GET /crabd HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    // Bytes of the frame protocol without an upgrade get nothing but a refusal.
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    let auth = sandcrab_protocol::encode_frame(&srv.token.to_request(0)).unwrap();
    tcp.write_all(&auth).await.unwrap();
    tcp.write_all(b"\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    srv.shutdown().await;
}

#[tokio::test]
async fn ws_an_upgrade_that_stalls_is_dropped_at_the_handshake_deadline() {
    let srv = WsServer::start(|c| c.ws.handshake_timeout = Duration::from_millis(300)).await;
    let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
    tcp.write_all(b"GET /crabd HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    assert_closed(&mut tcp, Duration::from_secs(3)).await;
    assert!(started.elapsed() >= Duration::from_millis(250));
    srv.shutdown().await;
}

/// Security: a connection counts in the pre-auth budget from accept, before its upgrade. A
/// flood of connections that never upgrade, or upgrade and never authenticate, is evicted
/// oldest first and cannot keep the real client out, even with long deadlines.
#[tokio::test]
async fn ws_upgrades_count_in_the_pre_auth_budget() {
    let srv = WsServer::start(|c| {
        c.max_connections = 2;
        c.max_pending = 4;
        c.ws.handshake_timeout = Duration::from_secs(30);
        c.auth.as_mut().unwrap().timeout = Duration::from_secs(30);
    })
    .await;
    let mut silent = Vec::new();
    let mut upgraded = Vec::new();
    for i in 0..24 {
        if i % 3 == 2 {
            upgraded.push(common::connect_raw(srv.addr).await);
        } else {
            let mut tcp = TcpStream::connect(srv.addr).await.unwrap();
            if i % 3 == 1 {
                tcp.write_all(b"GET /crabd HTTP/1.1\r\n").await.unwrap();
            }
            silent.push(tcp);
        }
    }
    for i in 0..2 {
        let mut c = srv.connect().await;
        send(&mut c, &req(1, "ping", json!({}))).await;
        assert_eq!(recv(&mut c).await["id"], json!(1), "client {i} served");
        upgraded.push(c);
        for _ in 0..8 {
            silent.push(TcpStream::connect(srv.addr).await.unwrap());
        }
    }
    // The oldest of each kind were evicted: closed now, not at the 30 s deadlines. For the
    // upgraded one that also means no closing handshake was waited for.
    assert_closed(&mut silent[0], Duration::from_secs(2)).await;
    assert_closed(&mut silent[1], Duration::from_secs(2)).await;
    assert_closed(&mut upgraded[0], Duration::from_secs(2)).await;
    drop((silent, upgraded));
    srv.shutdown().await;
}

// ---- auth -----------------------------------------------------------------------------------

/// The `auth` frame over the WebSocket transport, as `tcp_auth_refuses_missing_or_wrong_token_
/// and_runs_nothing` checks it over TCP.
#[tokio::test]
async fn ws_auth_refuses_a_missing_or_wrong_token_and_runs_nothing() {
    let srv =
        WsServer::start(|c| c.auth.as_mut().unwrap().timeout = Duration::from_millis(300)).await;
    let marker = srv.dir.path().join("pwned");
    let touch = req(
        1,
        "bash",
        json!({ "command": format!("touch {}", marker.display()) }),
    );
    let wrong = AuthToken::from_bytes(&[0xa5; AUTH_TOKEN_BYTES]);
    // 1. Tool call with no auth frame. 2. Wrong token, then a tool call. 3. Tunnel with no
    // auth. 4. `process.open` with no auth. 5. Silence until the auth timeout.
    for case in 0..5 {
        let mut c = common::connect_raw(srv.addr).await;
        match case {
            0 => send(&mut c, &touch).await,
            1 => {
                send(&mut c, &serde_json::to_value(wrong.to_request(0)).unwrap()).await;
                send(&mut c, &touch).await;
            }
            2 => send(&mut c, &req(1, "tunnel.open", json!({ "port": 22 }))).await,
            3 => {
                let p = ProcessOpenParams::new(
                    "00000000-0000-4000-8000-000000000001",
                    vec!["/bin/touch".into(), marker.display().to_string()],
                );
                codec::write_frame(&mut c, &p.to_request(1)).await.unwrap();
            }
            _ => {}
        }
        let resp = recv(&mut c).await;
        assert_eq!(
            error_code(&resp),
            codes::UNAUTHORIZED,
            "case {case}: {resp}"
        );
        assert!(
            !resp.to_string().contains(srv.token.expose()),
            "token leaked: {resp}"
        );
        assert_closed(&mut c, Duration::from_secs(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!marker.exists(), "an unauthenticated call ran");

    let mut c = srv.connect().await;
    send(&mut c, &touch).await;
    assert_eq!(recv(&mut c).await["result"]["exit_code"], json!(0));
    assert!(marker.exists());
    srv.shutdown().await;
}

// ---- tools ----------------------------------------------------------------------------------

#[tokio::test]
async fn ws_tool_calls_are_multiplexed_and_large_frames_survive() {
    let srv = WsServer::start(|_| {}).await;
    let mut c = srv.connect().await;
    send(
        &mut c,
        &req(
            1,
            "hello",
            json!({ "protocol_version": PROTOCOL_VERSION, "client": "ws-test" }),
        ),
    )
    .await;
    let hello = recv(&mut c).await;
    assert_eq!(
        hello["result"]["crabd_version"],
        sandcrab_guest::CRABD_VERSION
    );
    assert_eq!(
        hello["result"]["default_cwd"],
        srv.dir.path().display().to_string().as_str()
    );

    // A slow call does not block a fast one on the same connection.
    send(
        &mut c,
        &req("slow", "bash", json!({ "command": "sleep 0.4; echo slow" })),
    )
    .await;
    send(&mut c, &req("fast", "ping", json!({}))).await;
    assert_eq!(recv(&mut c).await["id"], "fast");
    let slow = recv(&mut c).await;
    assert_eq!(slow["id"], "slow");
    assert_eq!(slow["result"]["stdout"], "slow\n");

    // A 3 MiB frame each way: many messages out (64 KiB each), none over 1 MiB in.
    let content: String = (0..3 * 1024 * 1024u32)
        .map(|i| char::from(b'a' + (i % 23) as u8))
        .collect();
    send(
        &mut c,
        &req(
            2,
            "file_write",
            json!({ "path": "big.txt", "content": content }),
        ),
    )
    .await;
    let wrote = recv(&mut c).await;
    assert!(wrote["error"].is_null(), "{wrote}");
    let on_disk = std::fs::read_to_string(srv.dir.path().join("big.txt")).unwrap();
    assert!(on_disk == content, "file differs");
    send(
        &mut c,
        &req(
            3,
            "bash",
            json!({ "command": "cksum < big.txt; wc -c < big.txt" }),
        ),
    )
    .await;
    let sum = recv(&mut c).await;
    assert!(
        sum["result"]["stdout"]
            .as_str()
            .unwrap()
            .contains(&content.len().to_string()),
        "{sum}"
    );

    // Sixteen calls at once, answered on one connection.
    for i in 0..16 {
        send(
            &mut c,
            &req(
                100 + i,
                "bash",
                json!({ "command": format!("sleep 0.2; echo {i}") }),
            ),
        )
        .await;
    }
    let started = std::time::Instant::now();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..16 {
        let r = recv(&mut c).await;
        let id = r["id"].as_i64().unwrap();
        assert_eq!(r["result"]["stdout"], format!("{}\n", id - 100));
        seen.insert(id);
    }
    assert_eq!(seen.len(), 16);
    assert!(started.elapsed() < Duration::from_secs(3));
    srv.shutdown().await;
}

#[tokio::test]
async fn ws_shutdown_finishes_a_call_in_flight_then_closes() {
    let srv = WsServer::start(|_| {}).await;
    let mut c = srv.connect().await;
    send(
        &mut c,
        &req(1, "bash", json!({ "command": "sleep 0.3; echo done" })),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let addr = srv.addr;
    srv.shutdown().await;
    // The response was sent before the close frame, and the server is gone.
    assert_eq!(recv(&mut c).await["result"]["stdout"], "done\n");
    assert_closed(&mut c, Duration::from_secs(5)).await;
    assert!(TcpStream::connect(addr).await.is_err());
}

// ---- tunnel ---------------------------------------------------------------------------------

async fn tunnel(srv: &WsServer, port: u16) -> (UnixStream, Value) {
    let mut s = srv.connect().await;
    codec::write_frame(&mut s, &TunnelOpenParams { port }.to_request(1))
        .await
        .unwrap();
    let resp = recv(&mut s).await;
    (s, resp)
}

#[tokio::test]
async fn ws_tunnel_relays_bytes_and_ends_on_target_eof() {
    // Echoes until EOF.
    let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (s, _) = echo.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut r, mut w) = s.into_split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    // Sends 2 MiB and closes its output at once.
    let burst = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let burst_port = burst.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = burst.accept().await.unwrap();
            tokio::spawn(async move {
                let data: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| (i % 253) as u8).collect();
                s.write_all(&data).await.unwrap();
                s.shutdown().await.unwrap();
                let mut rest = Vec::new();
                let _ = s.read_to_end(&mut rest).await;
            });
        }
    });
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let srv = WsServer::start(|_| {}).await;

    let (mut s, resp) = tunnel(&srv, echo_port).await;
    assert!(resp["error"].is_null(), "{resp}");
    let data: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let (mut r, mut w) = s.split();
    let writing = async {
        w.write_all(&data).await.unwrap();
    };
    let mut back = vec![0u8; data.len()];
    let reading = tokio::time::timeout(Duration::from_secs(10), r.read_exact(&mut back));
    let ((), read) = tokio::join!(writing, reading);
    read.expect("echo in time").unwrap();
    assert!(back == data, "echo differs");
    drop(s);

    // A WebSocket has no half-close, so the target's EOF ends the tunnel: every byte, then
    // end of stream.
    let (mut s, resp) = tunnel(&srv, burst_port).await;
    assert!(resp["error"].is_null(), "{resp}");
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut got))
        .await
        .expect("end of stream in time")
        .unwrap();
    assert_eq!(got.len(), 2 * 1024 * 1024);
    assert!(got.iter().enumerate().all(|(i, &b)| b == (i % 253) as u8));

    let (mut s, resp) = tunnel(&srv, dead).await;
    assert_eq!(error_code(&resp), codes::NOT_FOUND, "{resp}");
    assert_closed(&mut s, Duration::from_secs(5)).await;
    srv.shutdown().await;
}

// ---- process.open ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Output {
    stdout: Vec<u8>,
    exit: Option<ProcessExit>,
}

/// Read records until `EXIT`, then expect the connection to close.
async fn collect<R: tokio::io::AsyncRead + Unpin>(rd: &mut R) -> Output {
    let mut dec = RecordDecoder::new(RecordChannel::ProcessOutput);
    let mut out = Output::default();
    let mut buf = vec![0u8; 128 * 1024];
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            while let Some(r) = dec.next_record().unwrap() {
                assert!(out.exit.is_none(), "a record after EXIT");
                match r.kind {
                    RecordKind::Stdout => out.stdout.extend(r.payload),
                    RecordKind::Exit => {
                        out.exit = Some(ProcessExit::from_payload(&r.payload).unwrap());
                    }
                    k => panic!("unexpected {k}"),
                }
            }
            let n = rd.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                dec.finish().unwrap();
                return;
            }
            dec.push(&buf[..n]);
        }
    })
    .await
    .expect("EXIT and close in time");
    out
}

fn params(id: u8, argv: &[&str]) -> ProcessOpenParams {
    let mut p = ProcessOpenParams::new(
        format!("00000000-0000-4000-8000-0000000000{id:02x}"),
        argv.iter().map(|s| (*s).to_owned()).collect(),
    );
    p.env.insert("PATH".into(), "/usr/bin:/bin".into());
    p
}

async fn open(srv: &WsServer, p: &ProcessOpenParams) -> UnixStream {
    let mut s = srv.connect().await;
    codec::write_frame(&mut s, &p.to_request(7)).await.unwrap();
    let ack = recv(&mut s).await;
    assert_eq!(ack["result"]["process_id"], p.process_id.as_str(), "{ack}");
    s
}

/// The supervisor owns its end of the socket pair and writes plain records; the pump in
/// `crabd serve` frames them. A program that writes megabytes and exits at once is the case
/// the spike lost the tail of: every byte and `EXIT` must arrive before the close.
#[tokio::test]
async fn ws_process_output_and_exit_arrive_before_the_close() {
    let srv = WsServer::start(|_| {}).await;
    for round in 0..5u8 {
        let p = params(
            round,
            &[
                "/bin/sh",
                "-c",
                "head -c 4000000 /dev/zero | tr '\\0' 'x'; exit 7",
            ],
        );
        let mut s = open(&srv, &p).await;
        let out = collect(&mut s).await;
        assert_eq!(out.stdout.len(), 4_000_000, "round {round}");
        assert!(out.stdout.iter().all(|&b| b == b'x'));
        assert_eq!(out.exit.unwrap().code, Some(7), "round {round}");
    }
    srv.shutdown().await;
}

#[tokio::test]
async fn ws_process_stdin_round_trip_and_close_kills_the_tree() {
    let srv = WsServer::start(|_| {}).await;
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut p = params(0x10, &["/bin/cat"]);
    p.stdin = StdinMode::Pipe;
    let s = open(&srv, &p).await;
    let (mut rd, mut wr) = tokio::io::split(s);
    let input = data.clone();
    let writer = tokio::spawn(async move {
        for chunk in input.chunks(60_000) {
            wr.write_all(&encode_record(RecordKind::Stdin, chunk).unwrap())
                .await
                .unwrap();
        }
        wr.write_all(&encode_record(RecordKind::StdinEof, b"").unwrap())
            .await
            .unwrap();
        wr
    });
    let out = collect(&mut rd).await;
    drop(writer.await.unwrap());
    assert!(out.stdout == data, "bytes differ");
    assert_eq!(out.exit.unwrap().code, Some(0));

    // A program that would run for a long time ends when its WebSocket is closed.
    let pidfile = srv.dir.path().join("pid");
    let script = format!("echo $$ > {}; exec sleep 1000", pidfile.display());
    let mut p = params(0x11, &["/bin/sh", "-c", &script]);
    p.kill_grace_ms = Some(100);
    let s = open(&srv, &p).await;
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the program started");
    drop(s);
    let mut c = srv.connect().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let probe = req(1, "bash", json!({ "command": format!("kill -0 {pid}") }));
            send(&mut c, &probe).await;
            if recv(&mut c).await["result"]["exit_code"] != json!(0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the program is gone after its connection closed");
    srv.shutdown().await;
}

// ---- messages and keep-alive ----------------------------------------------------------------

#[tokio::test]
async fn ws_a_text_message_closes_with_1003() {
    let srv = WsServer::start(|_| {}).await;
    // Before authentication, and after.
    let mut ws = common::upgrade(srv.addr, "/crabd").await.unwrap();
    ws.send(Message::text("{\"jsonrpc\":\"2.0\"}"))
        .await
        .unwrap();
    expect_close(&mut ws, CloseCode::Unsupported).await;

    let mut ws = common::authenticated_ws(srv.addr, &srv.token).await;
    ws.send(Message::text("hello")).await.unwrap();
    expect_close(&mut ws, CloseCode::Unsupported).await;
    srv.shutdown().await;
}

#[tokio::test]
async fn ws_an_oversized_message_closes_with_1009() {
    let srv = WsServer::start(|_| {}).await;
    let ws = common::authenticated_ws(srv.addr, &srv.token).await;
    let (mut tx, mut rx) = ws.split();
    // A ping request split over two messages still works: boundaries mean nothing.
    let ping =
        sandcrab_protocol::encode_frame(&RpcRequest::new(1, "ping", Some(json!({})))).unwrap();
    tx.send(Message::binary(ping[..5].to_vec())).await.unwrap();
    tx.send(Message::binary(ping[5..].to_vec())).await.unwrap();
    let Some(Message::Binary(answer)) = next_data(&mut rx).await else {
        panic!("no answer to ping");
    };
    let answer: RpcResponse = serde_json::from_slice(&answer[4..]).unwrap();
    assert!(matches!(answer.payload, ResponsePayload::Result(_)));
    // One byte over the limit. The send may block or fail: the server stops reading at the
    // frame header.
    tokio::spawn(async move {
        let _ = tx
            .send(Message::binary(vec![0u8; ws::MAX_MESSAGE + 1]))
            .await;
        tx
    });
    expect_close(&mut rx, CloseCode::Size).await;
    srv.shutdown().await;
}

fn fast_keep_alive(c: &mut ServerConfig) {
    c.ws.ping_interval = Duration::from_millis(100);
    c.ws.idle_timeout = Duration::from_millis(500);
}

#[tokio::test]
async fn ws_a_silent_peer_is_closed_and_a_live_one_is_kept() {
    let srv = WsServer::start(fast_keep_alive).await;
    // Live: reading answers the server's pings. Quiet for four idle timeouts, then served.
    let mut live = common::authenticated_ws(srv.addr, &srv.token).await;
    // Silent: authenticated, then it never reads, so it answers no ping.
    let mut silent = common::authenticated_ws(srv.addr, &srv.token).await;
    let quiet = tokio::time::timeout(Duration::from_secs(2), next_data(&mut live)).await;
    assert!(quiet.is_err(), "the live connection was closed: {quiet:?}");
    let ping =
        sandcrab_protocol::encode_frame(&RpcRequest::new(1, "ping", Some(json!({})))).unwrap();
    live.send(Message::binary(ping)).await.unwrap();
    assert!(matches!(
        next_data(&mut live).await,
        Some(Message::Binary(_))
    ));

    // What the server sent the silent one, read as raw bytes (a WebSocket client would try
    // to answer the pings of a connection that is gone): empty pings, then close 1008
    // "idle", then the socket closed.
    let mut raw = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        silent.get_mut().read_to_end(&mut raw),
    )
    .await
    .expect("the silent connection ended")
    .unwrap();
    let pings = raw.chunks(2).take_while(|c| *c == [0x89, 0x00]).count();
    assert!(pings >= 3, "{pings} pings: {raw:?}");
    assert_eq!(
        &raw[2 * pings..],
        [&[0x88, 6, 0x03, 0xf0][..], b"idle"].concat(),
        "{raw:?}"
    );
    srv.shutdown().await;
}
