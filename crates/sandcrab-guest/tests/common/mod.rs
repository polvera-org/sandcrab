//! A WebSocket client for the tests of `crabd serve --ws`: the upgrade by hand, then either
//! the raw WebSocket or a plain byte stream bridged through a Unix socket pair, so helpers
//! written for the Unix transport work unchanged.
#![allow(dead_code)]

use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use sandcrab_guest::codec;
use sandcrab_protocol::{AuthToken, RpcResponse, encode_frame};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixStream},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::Role},
};

pub type Ws = WebSocketStream<TcpStream>;

/// Send the upgrade request for `path`; the WebSocket, or the HTTP answer when refused.
pub async fn upgrade(addr: SocketAddr, path: &str) -> Result<Ws, String> {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match tcp.read_u8().await {
            Ok(b) => head.push(b),
            Err(_) => break,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    if !head.starts_with("HTTP/1.1 101 ") {
        return Err(head);
    }
    assert!(
        head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
        "{head}"
    );
    Ok(WebSocketStream::from_raw_socket(tcp, Role::Client, None).await)
}

/// Carry a byte stream over `ws`, as the host's connector will: binary messages out in
/// chunks of at most 64 KiB, a close frame when the local side ends, end of stream on the
/// peer's close frame. There is no half-close: shutting down the local write side closes
/// the whole connection.
pub fn bridge(ws: Ws) -> UnixStream {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let (mut sink, mut source) = ws.split();
    let (mut rd, wr) = theirs.into_split();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    if sink.send(Message::binary(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
                _ => {
                    let _ = sink.send(Message::Close(None)).await;
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        let mut wr = Some(wr);
        // Reading on after a close frame is what sends the reply to it.
        while let Some(Ok(msg)) = source.next().await {
            match msg {
                Message::Binary(b) => {
                    if let Some(w) = &mut wr
                        && w.write_all(&b).await.is_err()
                    {
                        wr = None;
                    }
                }
                Message::Close(_) => wr = None,
                _ => {}
            }
        }
    });
    ours
}

/// An unauthenticated byte stream to `crabd serve --ws` at `addr`.
pub async fn connect_raw(addr: SocketAddr) -> UnixStream {
    bridge(upgrade(addr, "/crabd").await.expect("upgrade"))
}

/// An authenticated byte stream to `crabd serve --ws` at `addr`.
pub async fn connect(addr: SocketAddr, token: &AuthToken) -> UnixStream {
    let mut s = connect_raw(addr).await;
    codec::write_frame(&mut s, &token.to_request(0))
        .await
        .unwrap();
    let payload = codec::read_frame(&mut s).await.unwrap().expect("auth ack");
    let ack: RpcResponse = serde_json::from_slice(&payload).unwrap();
    assert!(
        matches!(ack.payload, sandcrab_protocol::ResponsePayload::Result(_)),
        "{ack:?}"
    );
    s
}

/// An authenticated raw WebSocket: the `auth` frame in one binary message, the ack read.
pub async fn authenticated_ws(addr: SocketAddr, token: &AuthToken) -> Ws {
    let mut ws = upgrade(addr, "/crabd").await.expect("upgrade");
    let frame = encode_frame(&token.to_request(0)).unwrap();
    ws.send(Message::binary(frame)).await.unwrap();
    let mut got = Vec::new();
    while got.len() < 4 || got.len() < 4 + u32::from_be_bytes(got[..4].try_into().unwrap()) as usize
    {
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => got.extend_from_slice(&b),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("no auth ack: {other:?}"),
        }
    }
    let ack: RpcResponse = serde_json::from_slice(&got[4..]).unwrap();
    assert!(
        matches!(ack.payload, sandcrab_protocol::ResponsePayload::Result(_)),
        "{ack:?}"
    );
    ws
}
