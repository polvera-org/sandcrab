//! A client of `sandcrab server`: create, list and destroy sandboxes, and run a process in one
//! with its stdin and output as byte streams. The wire is [`crate::protocol::api`].
//!
//! ```no_run
//! use sandcrab_sdk::core::ProcessEvent;
//! use sandcrab_sdk::protocol::ProcessOpenParams;
//! use sandcrab_sdk::protocol::api::{ProcessSpawnParams, SandboxCreate};
//! use sandcrab_sdk::server_client::ServerClient;
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let client = ServerClient::new("/run/sandcrab-server/server.sock");
//! let sandbox = client.create(&SandboxCreate::new("base")).await?;
//! let id = uuid::Uuid::new_v4().to_string();
//! let (_stdin, mut output) = client
//!     .spawn(&ProcessSpawnParams {
//!         sandbox_id: sandbox.sandbox_id.clone(),
//!         open: ProcessOpenParams::new(id, vec!["/bin/uname".into()]),
//!     })
//!     .await?;
//! while let Some(event) = output.next().await? {
//!     if let ProcessEvent::Stdout(bytes) = event {
//!         print!("{}", String::from_utf8_lossy(&bytes));
//!     }
//! }
//! client.destroy(&sandbox.sandbox_id).await?;
//! # Ok(())
//! # }
//! ```
//!
//! **Every call opens its own connection**, so the client holds none: there is nothing to
//! reconnect, calls can run at the same time, and a call can be dropped (to bound it, wrap it
//! in `tokio::time::timeout`; one that was already sent may still take effect). A sandbox does
//! not depend on a connection. A process does: it ends when both of its halves are dropped.

use std::path::PathBuf;

use sandcrab_core::{BoxedStream, ProcessOutput, ProcessStdin, process_halves};
use sandcrab_protocol::api::{
    self, API_VERSION, ApiError, ProcessSpawnParams, SandboxCreate, SandboxDestroyParams,
    SandboxDestroyResult, SandboxInfo, SandboxList, SandboxListParams, ServerHelloParams,
    ServerHelloResult,
};
use sandcrab_protocol::{
    FrameError, HEADER_LEN, ResponsePayload, RpcMessage, RpcRequest, encode_frame, parse_header,
};
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Why a call to the server failed.
#[derive(Debug, Error)]
pub enum ServerClientError {
    /// The server could not be reached: nothing was sent.
    #[error("cannot connect to sandcrab server at {}: {source}", socket.display())]
    Unreachable {
        socket: PathBuf,
        source: std::io::Error,
    },
    /// The call cannot be sent, say because it is larger than a frame: it has no effect.
    #[error("cannot send the call to sandcrab server: {0}")]
    Unsendable(#[source] FrameError),
    /// The server answered with an error.
    #[error(transparent)]
    Refused(#[from] ApiError),
    /// The connection failed, or the answer made no sense, after the call was sent: it may
    /// have taken effect.
    #[error("no answer from sandcrab server: {0}")]
    Lost(String),
}

type Result<T> = std::result::Result<T, ServerClientError>;

/// See the [module docs](self).
#[derive(Debug, Clone)]
pub struct ServerClient {
    socket: PathBuf,
}

impl ServerClient {
    /// A client of the server that listens on `socket`. Connects nowhere yet.
    #[must_use]
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    /// `sandbox.create`.
    pub async fn create(&self, params: &SandboxCreate) -> Result<SandboxInfo> {
        self.call(api::METHOD_SANDBOX_CREATE, params).await
    }

    /// `sandbox.list`: the sandboxes of this process's uid that match every filter.
    pub async fn list(&self, params: &SandboxListParams) -> Result<Vec<SandboxInfo>> {
        let SandboxList(sandboxes) = self.call(api::METHOD_SANDBOX_LIST, params).await?;
        Ok(sandboxes)
    }

    /// `sandbox.destroy`. False: it was already gone.
    pub async fn destroy(&self, sandbox_id: &str) -> Result<bool> {
        let params = SandboxDestroyParams::new(sandbox_id);
        let r: SandboxDestroyResult = self.call(api::METHOD_SANDBOX_DESTROY, &params).await?;
        Ok(r.destroyed)
    }

    /// `process.spawn`: returns once the program runs. Its stdin takes bytes only with
    /// [`StdinMode::Pipe`](crate::StdinMode::Pipe). Dropping both halves stops the program and
    /// everything it started.
    ///
    /// Write the stdin and read the output at the same time (`tokio::join!`, or a task each).
    /// Nothing buffers without limit: a program like `cat` stops reading while its output is
    /// not read, and a large write then waits for ever.
    pub async fn spawn(
        &self,
        params: &ProcessSpawnParams,
    ) -> Result<(ProcessStdin, ProcessOutput)> {
        let mut stream = self.connect().await?;
        let _: api::ProcessSpawnAck = request(&mut stream, &params.to_request(1)).await?;
        Ok(process_halves(stream, params.open.stdin))
    }

    /// One control connection for one call: `server.hello`, then `method`.
    async fn call<T: DeserializeOwned>(&self, method: &str, params: &impl Serialize) -> Result<T> {
        let mut stream = self.connect().await?;
        let hello = ServerHelloParams {
            client: concat!("sandcrab-sdk/", env!("CARGO_PKG_VERSION")).to_owned(),
            api_version: API_VERSION.to_owned(),
        };
        let hello = api::request(1, api::METHOD_SERVER_HELLO, &hello);
        let _: ServerHelloResult = request(&mut stream, &hello).await?;
        request(&mut stream, &api::request(2, method, params)).await
    }

    async fn connect(&self) -> Result<BoxedStream> {
        match UnixStream::connect(&self.socket).await {
            Ok(s) => Ok(Box::new(s)),
            Err(source) => Err(ServerClientError::Unreachable {
                socket: self.socket.clone(),
                source,
            }),
        }
    }
}

/// Send `req` and read its answer, and not a byte more: records may follow it.
async fn request<T: DeserializeOwned>(stream: &mut BoxedStream, req: &RpcRequest) -> Result<T> {
    let lost = |e: &dyn std::fmt::Display| ServerClientError::Lost(format!("{}: {e}", req.method));
    let frame = encode_frame(req).map_err(ServerClientError::Unsendable)?;
    // A server that refuses the connection answers without reading, so a failed write is not
    // the end: the answer says why.
    let written = stream.write_all(&frame).await;
    loop {
        let mut header = [0u8; HEADER_LEN];
        if let Err(e) = stream.read_exact(&mut header).await {
            return Err(lost(&written.err().unwrap_or(e)));
        }
        let mut payload = vec![0u8; parse_header(header).map_err(|e| lost(&e))?];
        stream
            .read_exact(&mut payload)
            .await
            .map_err(|e| lost(&e))?;
        match RpcMessage::from_slice(&payload).map_err(|e| lost(&e))? {
            RpcMessage::Response(r) => {
                return match r.payload {
                    ResponsePayload::Result(v) => serde_json::from_value(v).map_err(|e| lost(&e)),
                    ResponsePayload::Error(e) => Err(ApiError::from_rpc_error(e).into()),
                };
            }
            // `sandbox.destroyed` and the like may come before the answer.
            RpcMessage::Notification(_) => {}
            RpcMessage::Request(_) => return Err(lost(&"the server sent a request")),
        }
    }
}
