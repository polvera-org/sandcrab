//! Spike: the unchanged `crabd` protocol over a WebSocket (a cloud sandbox's public port URL).
//!
//! `vercel-ws-spike <wss-url> <crabd-token-hex> [rounds]`
//!
//! [`WsConnector`] is the whole transport: one WebSocket per `crabd` connection, binary
//! messages carry the byte stream. Everything above it (auth frame, multiplexed client,
//! process connections) is the code every other backend uses.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use sandcrab_core::client::{BoxedStream, Connector, wait_ready};
use sandcrab_core::process::{ProcessEvent, open_process};
use sandcrab_core::AuthConnector;
use sandcrab_protocol::{
    AuthToken, BashParams, FileReadParams, FileWriteParams, ProcessOpenParams, StdinMode, ToolCall,
    ToolResult,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug)]
struct WsConnector {
    url: String,
}

#[async_trait]
impl Connector for WsConnector {
    async fn connect(&self) -> io::Result<BoxedStream> {
        let (ws, _) = tokio_tungstenite::connect_async(&self.url)
            .await
            .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e.to_string()))?;
        let (mut sink, mut source) = ws.split();
        let (ours, theirs) = tokio::io::duplex(256 * 1024);
        let (mut rd, mut wr) = tokio::io::split(theirs);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if sink.send(Message::binary(buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = sink.close().await;
        });
        tokio::spawn(async move {
            while let Some(Ok(msg)) = source.next().await {
                match msg {
                    Message::Binary(b) => {
                        if wr.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = wr.shutdown().await;
        });
        Ok(Box::new(ours))
    }
}

fn stats(label: &str, mut v: Vec<f64>) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| v[((v.len() as f64 - 1.0) * q).round() as usize];
    println!("{label}: n={} min={:.1} p50={:.1} p95={:.1} max={:.1} ms", v.len(), v[0], p(0.5), p(0.95), v[v.len() - 1]);
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// A process id in UUID form (the protocol requires one).
fn pid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn bash(cmd: &str) -> ToolCall {
    ToolCall::Bash(BashParams {
        command: cmd.into(),
        cwd: None,
        env: Default::default(),
        timeout_ms: Some(60_000),
    })
}

/// A synthetic workspace: `files` text files, about `bytes` in total, as a tar.gz.
fn make_workspace(files: usize, bytes: usize) -> Vec<u8> {
    let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(enc);
    let per = bytes / files;
    for i in 0..files {
        // Poorly compressible on purpose (a xorshift stream), so sizes mean something.
        let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ (i as u64);
        let data: Vec<u8> = (0..per)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0x3f) as u8 + b' '
            })
            .collect();
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, format!("src/dir{}/file{i}.txt", i % 20), data.as_slice()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("wss url");
    let token = AuthToken::parse(&args.next().expect("token hex"))?;
    let rounds: usize = args.next().map_or(20, |s| s.parse().unwrap());
    let conn = AuthConnector::new(Arc::new(WsConnector { url }), token).with_timeout(Duration::from_secs(20));

    let t = Instant::now();
    let ready = wait_ready(&conn, Instant::now() + Duration::from_secs(30)).await?;
    println!(
        "ready_ms={:.0} attempts={} crabd={} protocol={} tools={} cwd={}",
        ms(t), ready.attempts, ready.hello.crabd_version, ready.hello.protocol_version,
        ready.hello.tools.len(), ready.hello.default_cwd
    );
    let c = ready.client;

    // 1. Round trip: bash, file_write, file_read.
    let ToolResult::Bash(r) = c.call(bash("uname -sm; id -un; echo spike > marker; pwd")).await? else { panic!() };
    println!("bash exit={:?} stdout={:?}", r.exit_code, r.stdout);
    c.call(ToolCall::FileWrite(FileWriteParams { path: "hello.txt".into(), content: "hello from the host\n".into(), append: false })).await?;
    let ToolResult::FileRead(fr) = c.call(ToolCall::FileRead(FileReadParams { path: "hello.txt".into(), offset: None, limit: None })).await? else { panic!() };
    println!("file_read -> {}", format!("{fr:?}").chars().take(160).collect::<String>());

    // 2. Latency, sequential then 16 calls at once on the one multiplexed connection.
    let mut v = Vec::new();
    for _ in 0..rounds {
        let t = Instant::now();
        c.call(bash("true")).await?;
        v.push(ms(t));
    }
    stats("bash_true_seq", v);
    let mut v = Vec::new();
    for _ in 0..rounds {
        let t = Instant::now();
        c.call(ToolCall::FileRead(FileReadParams { path: "hello.txt".into(), offset: None, limit: None })).await?;
        v.push(ms(t));
    }
    stats("file_read_seq", v);
    let c = Arc::new(c);
    let t = Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let c = Arc::clone(&c);
        set.spawn(async move { c.call(bash("sleep 0.2")).await.map(|_| ()) });
    }
    while let Some(r) = set.join_next().await {
        r??;
    }
    println!("bash_sleep0.2_x16_parallel_total_ms={:.0}", ms(t));

    // 3. Process connection (own WebSocket): streamed output.
    let t = Instant::now();
    let mut p = open_process(&conn, &ProcessOpenParams::new(pid(1), vec!["sh".into(), "-c".into(), "echo one; sleep 0.3; echo two".into()]), Duration::from_secs(20)).await?;
    let opened = ms(t);
    let mut out = Vec::new();
    while let Some(ev) = p.output().next().await? {
        match ev {
            ProcessEvent::Stdout(b) => out.extend(b),
            ProcessEvent::Exit(e) => println!("process open_ms={opened:.0} total_ms={:.0} exit={:?} out={:?}", ms(t), e.code, String::from_utf8_lossy(&out)),
            ProcessEvent::Stderr(_) => {}
        }
    }

    // 4. Sync-in / sync-out of a workspace as tar.gz over process connections.
    for (files, bytes) in [(200usize, 2usize << 20), (2000, 20 << 20)] {
        let archive = make_workspace(files, bytes);
        let dir = format!("ws-{files}");
        c.call(bash(&format!("rm -rf {dir}; mkdir -p {dir}"))).await?;
        let t = Instant::now();
        let mut params = ProcessOpenParams::new(pid(2 + files as u64), vec!["tar".into(), "-xzf".into(), "-".into(), "-C".into(), dir.clone()]);
        params.stdin = StdinMode::Pipe;
        let p = open_process(&conn, &params, Duration::from_secs(20)).await?;
        let (mut stdin, mut output) = p.into_split();
        for chunk in archive.chunks(48 * 1024) {
            stdin.write(chunk).await?;
        }
        stdin.close().await?;
        let mut code = None;
        while let Some(ev) = output.next().await? {
            if let ProcessEvent::Exit(e) = ev {
                code = e.code;
            }
        }
        let in_ms = ms(t);
        let t = Instant::now();
        let mut p = open_process(&conn, &ProcessOpenParams::new(pid(3 + files as u64), vec!["tar".into(), "-czf".into(), "-".into(), "-C".into(), dir.clone(), ".".into()]), Duration::from_secs(20)).await?;
        let mut back = Vec::new();
        let mut out_code = None;
        while let Some(ev) = p.output().next().await? {
            match ev {
                ProcessEvent::Stdout(b) => back.extend(b),
                ProcessEvent::Exit(e) => out_code = e.code,
                ProcessEvent::Stderr(_) => {}
            }
        }
        let out_ms = ms(t);
        let n = tar::Archive::new(flate2::read::GzDecoder::new(back.as_slice())).entries()?.filter(|e| e.as_ref().is_ok_and(|e| e.header().entry_type().is_file())).count();
        println!(
            "sync files={files} archive={:.1}MiB in_ms={in_ms:.0} (exit {code:?}, {:.1} MiB/s) out_ms={out_ms:.0} (exit {out_code:?}, {:.1}MiB, {n} files back)",
            archive.len() as f64 / 1048576.0,
            archive.len() as f64 / 1048576.0 / (in_ms / 1000.0),
            back.len() as f64 / 1048576.0
        );
    }
    c.close().await;
    Ok(())
}
