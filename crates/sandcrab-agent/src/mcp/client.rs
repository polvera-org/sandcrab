//! One MCP server over streamable HTTP: JSON-RPC requests as POSTs, answers as JSON or SSE.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::HttpServer;

/// The protocol revision asked for; the server's answer is what later requests name.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Largest response body read.
const BODY_MAX: usize = 8 * 1024 * 1024;
/// Most `tools/list` pages followed.
const MAX_PAGES: usize = 16;
/// Longest JSON-RPC error message of a server that is kept: it goes into a tool result (the
/// conversation, the journal) or into the error a client reads.
pub const ERROR_MESSAGE_MAX: usize = 2 * 1024;
/// How much of a refusal's body is read to see whether it is about the session.
const REFUSAL_BODY_MAX: usize = 4 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a message nobody waits for may take to send: the answer to a request of the
/// server, `notifications/cancelled`, the DELETE that ends a session.
const SIDE_MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

/// A failed exchange with an MCP server. No variant carries a header or a full URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpError {
    #[error("MCP server `{server}` ({url}): HTTP {status}")]
    Http {
        server: String,
        url: String,
        status: u16,
    },
    #[error("MCP server `{server}` ({url}): {message}")]
    Transport {
        server: String,
        url: String,
        message: String,
    },
    #[error("MCP server `{server}`: {message}")]
    Protocol { server: String, message: String },
    #[error("MCP server `{server}`: error {code}: {message}")]
    Rpc {
        server: String,
        code: i64,
        message: String,
    },
    #[error("MCP server `{server}`: no answer in time while {what}")]
    Timeout { server: String, what: String },
    /// The caller stopped waiting ([`McpClient::request_until`]); the server was told.
    #[error("MCP server `{server}`: the request was given up ({reason})")]
    Stopped { server: String, reason: String },
}

impl McpError {
    /// Stable code for a tool result.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Http { .. } | Self::Transport { .. } | Self::Timeout { .. } => "mcp_unavailable",
            Self::Protocol { .. } => "mcp_protocol_error",
            Self::Rpc { .. } => "mcp_error",
            Self::Stopped { .. } => "cancelled",
        }
    }

    /// The configured name of the server that failed.
    #[must_use]
    pub fn server(&self) -> &str {
        match self {
            Self::Http { server, .. }
            | Self::Transport { server, .. }
            | Self::Protocol { server, .. }
            | Self::Rpc { server, .. }
            | Self::Timeout { server, .. }
            | Self::Stopped { server, .. } => server,
        }
    }
}

/// A tool as its server lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Reads a `text/event-stream` body as it arrives: bytes in, the `data` of every complete
/// event out. Events end with a blank line; an event's `data:` lines are joined by
/// newlines; `event:`, `id:`, `retry:` and comment lines are not needed here. Lines end
/// with `\n` or `\r\n`. Only whole lines are decoded, so a multi-byte character split
/// between two chunks is never cut.
#[derive(Debug, Default)]
pub struct SseReader {
    /// Bytes of the line still arriving.
    line: Vec<u8>,
    /// `data:` lines of the event still arriving.
    data: Vec<String>,
}

impl SseReader {
    /// Feed `chunk`; the data of the events it completed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in chunk {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            if self.line.is_empty() {
                if !self.data.is_empty() {
                    out.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(d) = self.line.strip_prefix(b"data:") {
                let d = d.strip_prefix(b" ").unwrap_or(d);
                self.data.push(String::from_utf8_lossy(d).into_owned());
            }
            self.line.clear();
        }
        out
    }

    /// Bytes held for a line that has not ended yet.
    #[must_use]
    pub fn pending(&self) -> usize {
        // One byte per line on top of its text: an event of empty `data:` lines grows too.
        self.line.len() + self.data.iter().map(|d| d.len() + 1).sum::<usize>()
    }
}

/// What one JSON-RPC message of a server is, to a client waiting for the answer to `want`.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    /// The answer (a result or an error) to the request waited for.
    Answer(Value),
    /// A request of the server (`ping`, `sampling/createMessage`, `roots/list`, ...): it
    /// waits for an answer.
    Request { id: Value, method: String },
    /// A notification (`notifications/progress`, `notifications/tools/list_changed`, ...).
    Notification { method: String },
    /// Anything else: an answer to another request, not a JSON-RPC message.
    Other,
}

/// Sort one message of a response body or an event stream.
#[must_use]
pub fn classify(v: &Value, want: u64) -> ServerMessage {
    if let Some(method) = v["method"].as_str() {
        return match v.get("id").filter(|id| !id.is_null()) {
            Some(id) => ServerMessage::Request {
                id: id.clone(),
                method: method.to_owned(),
            },
            None => ServerMessage::Notification {
                method: method.to_owned(),
            },
        };
    }
    if v["id"].as_u64() == Some(want) && (v.get("result").is_some() || v.get("error").is_some()) {
        return ServerMessage::Answer(v.clone());
    }
    ServerMessage::Other
}

/// The JSON-RPC messages of one event's data or one JSON body: an object, or (protocol
/// revision 2025-03-26) a batch of them.
fn messages(text: &str) -> Vec<Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(a)) => a,
        Ok(v @ Value::Object(_)) => vec![v],
        _ => Vec::new(),
    }
}

/// The answer to a request of the server: `ping` is answered, as the protocol asks of
/// every side; anything else (sampling, elicitation, roots) is refused as a method this
/// client does not have, so the server's handler fails at once instead of waiting.
#[must_use]
pub fn answer_to_server(id: &Value, method: &str) -> Value {
    if method == "ping" {
        return json!({"jsonrpc": "2.0", "id": id, "result": {}});
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": METHOD_NOT_FOUND, "message": "Method not found: this client only calls tools"},
    })
}

/// The JSON-RPC answer to request `id` in a complete SSE body. Other messages on the stream
/// (the server's notifications and requests) are skipped.
#[must_use]
pub fn sse_response(body: &str, id: u64) -> Option<Value> {
    SseReader::default()
        .push(body.as_bytes())
        .iter()
        .flat_map(|data| messages(data))
        .find_map(|v| match classify(&v, id) {
            ServerMessage::Answer(a) => Some(a),
            _ => None,
        })
}

/// Does HTTP `status` on a request that named a session mean the server no longer knows
/// that session? 404 is what the protocol says. The TypeScript SDK's example server (and
/// servers copied from it) answers 400 with a body that says so (`Bad Request: No valid
/// session ID provided`), so a 400 counts only when its `body` names the session. Any
/// other 400 is the server refusing this request: opening a new session and sending a
/// `tools/call` again would run nothing new at best and something twice at worst.
#[must_use]
pub fn session_is_gone(status: u16, sent_session: bool, body: &str) -> bool {
    sent_session
        && (status == 404 || (status == 400 && body.to_ascii_lowercase().contains("session")))
}

/// Is `version` shaped like a protocol revision (`2025-06-18`)? What the server answers is
/// sent back as a header on every later request.
#[must_use]
pub fn valid_protocol_version(version: &str) -> bool {
    version.len() == 10
        && version.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// Why one POST failed.
enum PostError {
    /// The server does not know the session this request named.
    SessionGone {
        session: String,
        status: u16,
    },
    Failed(McpError),
}

impl From<McpError> for PostError {
    fn from(e: McpError) -> Self {
        Self::Failed(e)
    }
}

/// A connected (initialized) server.
pub struct McpClient {
    http: reqwest::Client,
    server: HttpServer,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next_id: AtomicU64,
    /// Held while a new session is opened in place of a forgotten one.
    renewing: tokio::sync::Mutex<()>,
    /// Sessions opened after the first one.
    renewals: AtomicU64,
    /// The server said its tool list changed.
    tools_changed: AtomicBool,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// `initialize`, then `notifications/initialized`.
    pub async fn connect(server: HttpServer) -> Result<Self, McpError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect could carry the credentials somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            // Never through a proxy, whatever `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` say.
            // The server is named by the host that started this process and is usually on
            // loopback: a proxy meant for the model API would receive the request, with the
            // bearer token of its `Authorization` header in clear over `http://`.
            .no_proxy()
            // One connection per request. A session lives for hours and its server closes
            // idle connections when it likes (Node: after 5 s) or restarts: a kept
            // connection that died is a failed tool call. Calls are rare; a handshake is
            // cheap next to that.
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| McpError::Transport {
                server: server.name.clone(),
                url: server.safe_url(),
                message: e.without_url().to_string(),
            })?;
        let me = Self {
            http,
            server,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next_id: AtomicU64::new(1),
            renewing: tokio::sync::Mutex::new(()),
            renewals: AtomicU64::new(0),
            tools_changed: AtomicBool::new(false),
        };
        me.initialize().await?;
        Ok(me)
    }

    #[must_use]
    pub fn server(&self) -> &HttpServer {
        &self.server
    }

    /// How many times a new session was opened because the server forgot the last one.
    #[must_use]
    pub fn renewals(&self) -> u64 {
        self.renewals.load(Ordering::Relaxed)
    }

    /// Whether the server announced a changed tool list since this was last asked.
    pub fn take_tools_changed(&self) -> bool {
        self.tools_changed.swap(false, Ordering::Relaxed)
    }

    fn session_id(&self) -> Option<String> {
        self.session.lock().expect("lock").clone()
    }

    fn transport(&self, e: &reqwest::Error) -> McpError {
        let kind = if e.is_timeout() {
            "timed out"
        } else if e.is_connect() {
            "cannot connect"
        } else {
            "request failed"
        };
        // Not the error's own text: it can quote the URL, and a URL can hold a secret.
        McpError::Transport {
            server: self.server.name.clone(),
            url: self.server.safe_url(),
            message: kind.to_owned(),
        }
    }

    fn protocol(&self, message: impl Into<String>) -> McpError {
        McpError::Protocol {
            server: self.server.name.clone(),
            message: self.server.scrub(&message.into()),
        }
    }

    /// Open a session: `initialize` without a session id, then `notifications/initialized`.
    async fn initialize(&self) -> Result<(), McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "sandcrab-agent", "version": env!("CARGO_PKG_VERSION")},
            },
        });
        let answer = match self.post(&message, Some(id), true).await {
            Ok(a) => a.ok_or_else(|| self.protocol("no answer"))?,
            Err(PostError::Failed(e)) => return Err(e),
            Err(PostError::SessionGone { status, .. }) => return Err(self.http_error(status)),
        };
        let init = self.result_of(&answer)?;
        let version = init["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION);
        if !valid_protocol_version(version) {
            return Err(
                self.protocol("the server answered with a protocol version that is not one")
            );
        }
        *self.protocol.lock().expect("lock") = Some(version.to_owned());
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        match self.post(&ready, None, false).await {
            Ok(_) => Ok(()),
            Err(PostError::Failed(e)) => Err(e),
            Err(PostError::SessionGone { status, .. }) => Err(self.http_error(status)),
        }
    }

    /// The server forgot `gone`: open a new session, unless another request already did.
    async fn renew(&self, gone: &str) -> Result<(), McpError> {
        let _one_at_a_time = self.renewing.lock().await;
        if self.session_id().as_deref() != Some(gone) {
            return Ok(());
        }
        self.initialize().await?;
        self.renewals.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            server = %self.server.name,
            "the MCP server no longer knew the session; a new one was opened"
        );
        Ok(())
    }

    fn http_error(&self, status: u16) -> McpError {
        McpError::Http {
            server: self.server.name.clone(),
            url: self.server.safe_url(),
            status,
        }
    }

    fn result_of(&self, answer: &Value) -> Result<Value, McpError> {
        if let Some(e) = answer.get("error").filter(|e| !e.is_null()) {
            return Err(McpError::Rpc {
                server: self.server.name.clone(),
                code: e["code"].as_i64().unwrap_or(0),
                message: super::clip(
                    &self.server.scrub(e["message"].as_str().unwrap_or("error")),
                    ERROR_MESSAGE_MAX,
                ),
            });
        }
        Ok(answer["result"].clone())
    }

    /// A request with the configured headers and, unless it is `opening` a session, the
    /// session id and the protocol version. Also returns the session id it names.
    fn builder(
        &self,
        method: reqwest::Method,
        opening: bool,
    ) -> (reqwest::RequestBuilder, Option<String>) {
        let mut req = self.http.request(method, &self.server.url);
        for (k, v) in self.server.headers() {
            req = req.header(k, v);
        }
        if opening {
            return (req, None);
        }
        let session = self.session_id();
        if let Some(s) = &session {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(p) = self.protocol.lock().expect("lock").as_deref() {
            req = req.header("MCP-Protocol-Version", p);
        }
        (req, session)
    }

    /// What a message that is not the awaited answer asks of this client.
    async fn on_side_message(&self, message: ServerMessage) {
        match message {
            ServerMessage::Request { id, method } => {
                tracing::debug!(
                    server = %self.server.name,
                    method = %self.server.scrub(&method),
                    "a request of the MCP server was answered without being served"
                );
                self.send_aside(answer_to_server(&id, &method)).await;
            }
            ServerMessage::Notification { method } => {
                if method == "notifications/tools/list_changed" {
                    self.tools_changed.store(true, Ordering::Relaxed);
                }
            }
            ServerMessage::Answer(_) | ServerMessage::Other => {}
        }
    }

    /// POST a message nobody waits for, in bounded time. Failures are not reported: there
    /// is nobody to tell.
    /// Boxed: reading an answer can send one, so the two futures name each other.
    fn send_aside(&self, message: Value) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let sent =
                tokio::time::timeout(SIDE_MESSAGE_TIMEOUT, self.post(&message, None, false)).await;
            if !matches!(sent, Ok(Ok(_))) {
                tracing::debug!(
                    server = %self.server.name,
                    "a message to the MCP server was not delivered"
                );
            }
        })
    }

    /// POST one message. With `want`, wait for the answer to that request id (a JSON body,
    /// or the matching event of an SSE stream) and return it. Requests and notifications of
    /// the server that arrive before the answer are dealt with on the way. `opening`: the
    /// message is the `initialize` of a new session, whose id the answer brings.
    async fn post(
        &self,
        message: &Value,
        want: Option<u64>,
        opening: bool,
    ) -> Result<Option<Value>, PostError> {
        let body = serde_json::to_vec(message).map_err(|e| self.protocol(e.to_string()))?;
        let (req, sent_session) = self.builder(reqwest::Method::POST, opening);
        let req = req
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body);
        let mut resp = req.send().await.map_err(|e| self.transport(&e))?;
        let status = resp.status();
        if !status.is_success() {
            let mut body = String::new();
            if sent_session.is_some() && status.as_u16() == 400 {
                // Only to tell "I do not know this session" from any other refusal.
                let mut bytes: Vec<u8> = Vec::new();
                while bytes.len() < REFUSAL_BODY_MAX
                    && let Ok(Some(chunk)) = resp.chunk().await
                {
                    let room = REFUSAL_BODY_MAX - bytes.len();
                    bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                body = String::from_utf8_lossy(&bytes).into_owned();
            }
            if let Some(session) = sent_session
                && session_is_gone(status.as_u16(), true, &body)
            {
                return Err(PostError::SessionGone {
                    session,
                    status: status.as_u16(),
                });
            }
            return Err(self.http_error(status.as_u16()).into());
        }
        if opening {
            // A server without sessions sends no id: then none is named from here on.
            *self.session.lock().expect("lock") = resp
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
        }
        let Some(id) = want else {
            return Ok(None);
        };
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.trim_start().starts_with("text/event-stream"));
        let too_large = || self.protocol(format!("the response is larger than {BODY_MAX} bytes"));
        if sse {
            let mut reader = SseReader::default();
            while let Some(chunk) = resp.chunk().await.map_err(|e| self.transport(&e))? {
                for data in reader.push(&chunk) {
                    for v in messages(&data) {
                        match classify(&v, id) {
                            // Dropping the response closes the stream.
                            ServerMessage::Answer(a) => return Ok(Some(a)),
                            other => self.on_side_message(other).await,
                        }
                    }
                }
                if reader.pending() > BODY_MAX {
                    return Err(too_large().into());
                }
            }
            return Err(self
                .protocol("the event stream ended without the answer")
                .into());
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| self.transport(&e))? {
            if bytes.len() + chunk.len() > BODY_MAX {
                return Err(too_large().into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes);
        let all = messages(&text);
        if all.is_empty() {
            return Err(self.protocol("the response is not JSON").into());
        }
        let mut answer = None;
        for v in all {
            match classify(&v, id) {
                ServerMessage::Answer(a) => answer = Some(a),
                other => self.on_side_message(other).await,
            }
        }
        match answer {
            Some(a) => Ok(Some(a)),
            None => Err(self.protocol("the response answers another request").into()),
        }
    }

    /// One request; the `result` of its answer. `sent` is set to the id of the request as
    /// it goes out. When the server answers that it does not know the session (it
    /// restarted, or the session expired), a new session is opened and the request is sent
    /// once more: it was refused, not run.
    async fn request_tracked(
        &self,
        method: &str,
        params: &Value,
        sent: &AtomicU64,
    ) -> Result<Value, McpError> {
        let mut renewed = false;
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            sent.store(id, Ordering::Relaxed);
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            match self.post(&message, Some(id), false).await {
                Ok(answer) => {
                    let answer = answer.ok_or_else(|| self.protocol("no answer"))?;
                    return self.result_of(&answer);
                }
                Err(PostError::Failed(e)) => return Err(e),
                Err(PostError::SessionGone { status, .. }) if renewed => {
                    return Err(self.http_error(status));
                }
                Err(PostError::SessionGone { session, .. }) => {
                    self.renew(&session).await?;
                    renewed = true;
                }
            }
        }
    }

    /// One request; the `result` of its answer.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        self.request_tracked(method, &params, &AtomicU64::new(0))
            .await
    }

    /// One request, given up when `stop` resolves (with the reason). The server is then
    /// told with `notifications/cancelled`, from a task of its own so that the caller does
    /// not wait for it, and the HTTP request is dropped.
    pub async fn request_until(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        stop: impl Future<Output = &'static str> + Send,
    ) -> Result<Value, McpError> {
        let sent = AtomicU64::new(0);
        let reason = tokio::select! {
            biased;
            reason = stop => reason,
            r = self.request_tracked(method, &params, &sent) => return r,
        };
        let id = sent.load(Ordering::Relaxed);
        if id != 0 {
            let me = self.clone();
            tokio::spawn(async move {
                me.send_aside(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": id, "reason": reason},
                }))
                .await;
            });
        }
        Err(McpError::Stopped {
            server: self.server.name.clone(),
            reason: reason.to_owned(),
        })
    }

    /// Every tool of the server (`tools/list`, following `nextCursor`).
    pub async fn list_tools(&self) -> Result<Vec<RemoteTool>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request("tools/list", params).await?;
            for t in page["tools"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                let Some(name) = t["name"].as_str().filter(|n| !n.is_empty()) else {
                    continue;
                };
                out.push(RemoteTool {
                    name: name.to_owned(),
                    description: t["description"].as_str().unwrap_or("").to_owned(),
                    input_schema: t["inputSchema"].clone(),
                });
            }
            cursor = page["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            // More than is taken anyway: the rest is not asked for.
            if cursor.is_none() || out.len() > super::MAX_TOOLS_PER_SERVER {
                break;
            }
        }
        Ok(out)
    }

    /// `tools/call`; the raw result (`content`, `isError`, `structuredContent`). Given up
    /// when `stop` resolves ([`Self::request_until`]).
    pub async fn call_tool(
        self: &Arc<Self>,
        name: &str,
        arguments: Value,
        stop: impl Future<Output = &'static str> + Send,
    ) -> Result<Value, McpError> {
        let arguments = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        self.request_until(
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            stop,
        )
        .await
    }

    /// End the session on the server (HTTP DELETE), in bounded time, so that a server that
    /// keeps per-session state can drop it. A server without sessions is not asked; one
    /// that does not allow the request (405) is left alone.
    pub async fn close(&self) {
        if self.session_id().is_none() {
            return;
        }
        let (req, _) = self.builder(reqwest::Method::DELETE, false);
        let _ = tokio::time::timeout(SIDE_MESSAGE_TIMEOUT, req.send()).await;
        *self.session.lock().expect("lock") = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_found_among_the_events_of_a_stream() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n\
                    : keep-alive\n\n\
                    id: 7\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\r\ndata: \"result\":{\"ok\":true}}\r\n\r\n";
        assert_eq!(
            sse_response(body, 2).unwrap()["result"],
            json!({"ok": true})
        );
        assert!(sse_response(body, 3).is_none());
        // An event that is still arriving is not read.
        let partial = "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n";
        assert!(sse_response(partial, 2).is_none());
        assert!(sse_response(&format!("{partial}\n"), 2).is_some());
        // A request from the server with the same id is not an answer.
        let request =
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"sampling/createMessage\"}\n\n";
        assert!(sse_response(request, 2).is_none());
        let error =
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-1,\"message\":\"x\"}}\n\n";
        assert_eq!(sse_response(error, 2).unwrap()["error"]["code"], -1);
    }

    /// Streams the TypeScript SDK's server (1.32.2, `tests/fixtures/mcp-server`) sent in
    /// answer to a `tools/call` with id 7, as recorded with curl. `ask_client`: the tool
    /// pinged the client and asked for its roots; curl answered neither, so the server gave
    /// both up (a client that answers gets the same requests).
    const RECORDED_ASK_CLIENT: &str = "event: message\ndata: {\"method\":\"ping\",\"jsonrpc\":\"2.0\",\"id\":0}\n\n\
        event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":0,\"reason\":\"McpError: MCP error -32001: Request timed out\"}}\n\n\
        event: message\ndata: {\"method\":\"roots/list\",\"jsonrpc\":\"2.0\",\"id\":1}\n\n\
        event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1,\"reason\":\"McpError: MCP error -32001: Request timed out\"}}\n\n\
        event: message\ndata: {\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ping: MCP error -32001: Request timed out; roots/list: -32001 MCP error -32001: Request timed out\"}]},\"jsonrpc\":\"2.0\",\"id\":7}\n\n";
    /// `progress` with a progress token: log messages and progress (the first of two
    /// steps), then the answer.
    const RECORDED_PROGRESS: &str = "event: message\ndata: {\"method\":\"notifications/message\",\"params\":{\"level\":\"info\",\"data\":\"step 1\"},\"jsonrpc\":\"2.0\"}\n\n\
        event: message\ndata: {\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"p1\",\"progress\":1,\"total\":2},\"jsonrpc\":\"2.0\"}\n\n\
        event: message\ndata: {\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"done after 2 steps\"}]},\"jsonrpc\":\"2.0\",\"id\":7}\n\n";
    /// `add_tool`: the tool list changed.
    const RECORDED_LIST_CHANGED: &str = "event: message\ndata: {\"method\":\"notifications/tools/list_changed\",\"jsonrpc\":\"2.0\"}\n\n\
        event: message\ndata: {\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"a tool was added\"}]},\"jsonrpc\":\"2.0\",\"id\":7}\n\n";
    /// A tool the server does not have.
    const RECORDED_ERROR: &str = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{\"code\":-32603,\"message\":\"unknown tool nope\"}}\n\n";

    /// Every message of `body`, read in chunks of `size` bytes.
    fn read(body: &str, size: usize) -> Vec<ServerMessage> {
        let mut reader = SseReader::default();
        let mut seen = Vec::new();
        for chunk in body.as_bytes().chunks(size) {
            for data in reader.push(chunk) {
                seen.extend(messages(&data).iter().map(|v| classify(v, 7)));
            }
        }
        assert_eq!(reader.pending(), 0);
        seen
    }

    fn notification(method: &str) -> ServerMessage {
        ServerMessage::Notification {
            method: method.into(),
        }
    }

    #[test]
    fn recorded_streams_are_read_in_any_chunking_and_every_message_is_sorted() {
        // Byte by byte, in sevens, whole: the same messages.
        for size in [1, 7, 4096] {
            let seen = read(RECORDED_ASK_CLIENT, size);
            assert_eq!(seen.len(), 5, "chunks of {size}");
            assert_eq!(
                seen[0],
                ServerMessage::Request {
                    id: json!(0),
                    method: "ping".into()
                }
            );
            assert_eq!(seen[1], notification("notifications/cancelled"));
            assert_eq!(
                seen[2],
                ServerMessage::Request {
                    id: json!(1),
                    method: "roots/list".into()
                }
            );
            assert!(matches!(&seen[4], ServerMessage::Answer(a) if a["id"] == 7));

            let seen = read(RECORDED_PROGRESS, size);
            assert_eq!(seen[0], notification("notifications/message"));
            assert_eq!(seen[1], notification("notifications/progress"));
            assert!(
                matches!(&seen[2], ServerMessage::Answer(a) if a["result"]["content"][0]["text"] == "done after 2 steps")
            );

            let seen = read(RECORDED_LIST_CHANGED, size);
            assert_eq!(seen[0], notification("notifications/tools/list_changed"));
            assert!(matches!(&seen[1], ServerMessage::Answer(_)));

            let seen = read(RECORDED_ERROR, size);
            assert!(matches!(&seen[0], ServerMessage::Answer(a) if a["error"]["code"] == -32603));
        }
        assert_eq!(
            sse_response(RECORDED_ASK_CLIENT, 7).unwrap()["id"],
            json!(7)
        );
        // A character split between two chunks is not cut.
        let mut reader = SseReader::default();
        let event = "data: {\"t\":\"caf\u{e9} \u{1f980}\"}\n\n".as_bytes();
        let mut out = Vec::new();
        for chunk in event.chunks(1) {
            out.extend(reader.push(chunk));
        }
        assert_eq!(out, ["{\"t\":\"caf\u{e9} \u{1f980}\"}"]);
        // The priming event of a resumable stream has an id and empty data: no message.
        let mut reader = SseReader::default();
        let primed = reader.push(b"id: ev-1\nretry: 1000\ndata: \n\n");
        assert!(primed.iter().all(|d| messages(d).is_empty()), "{primed:?}");
        // An answer to another request, and a batch.
        assert_eq!(
            classify(&json!({"jsonrpc": "2.0", "id": 8, "result": {}}), 7),
            ServerMessage::Other
        );
        assert_eq!(
            messages("[{\"id\":7,\"result\":{}},{\"method\":\"x\"}]").len(),
            2
        );
    }

    #[test]
    fn a_ping_of_the_server_is_answered_and_other_requests_are_refused() {
        assert_eq!(
            answer_to_server(&json!(0), "ping"),
            json!({"jsonrpc": "2.0", "id": 0, "result": {}})
        );
        for method in ["roots/list", "sampling/createMessage", "elicitation/create"] {
            let a = answer_to_server(&json!("srv-3"), method);
            assert_eq!(a["id"], "srv-3");
            assert_eq!(a["error"]["code"], -32601, "{method}");
            assert!(a.get("result").is_none());
        }
    }

    #[test]
    fn a_forgotten_session_is_told_from_other_refusals() {
        // The protocol's answer, and the TypeScript SDK example's.
        let sdk = r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"Bad Request: No valid session ID provided"},"id":null}"#;
        assert!(session_is_gone(404, true, ""));
        assert!(session_is_gone(400, true, sdk));
        // A 400 that is about the request, not the session: the call is not sent again.
        assert!(!session_is_gone(400, true, ""));
        assert!(!session_is_gone(
            400,
            true,
            r#"{"error":{"message":"invalid arguments: `to` is required"}}"#
        ));
        // Without a session there is nothing to renew: these are plain failures.
        assert!(!session_is_gone(404, false, ""));
        assert!(!session_is_gone(400, false, sdk));
        for status in [401, 403, 405, 500, 502] {
            assert!(!session_is_gone(status, true, sdk), "{status}");
        }
    }

    #[test]
    fn a_protocol_version_is_a_date_and_an_event_of_empty_lines_counts() {
        assert!(valid_protocol_version("2025-06-18"));
        assert!(valid_protocol_version("2024-11-05"));
        for bad in [
            "",
            "latest",
            "2025-06-18\r\nX-Evil: 1",
            "2025/06/18",
            "20250618xx",
        ] {
            assert!(!valid_protocol_version(bad), "{bad:?}");
        }
        let mut r = SseReader::default();
        assert!(r.push("data:\n".repeat(1000).as_bytes()).is_empty());
        assert!(r.pending() >= 1000, "{}", r.pending());
    }

    #[test]
    fn errors_have_codes_and_no_secrets_by_construction() {
        let e = McpError::Http {
            server: "app".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            status: 401,
        };
        assert_eq!(
            e.to_string(),
            "MCP server `app` (http://127.0.0.1:1/mcp): HTTP 401"
        );
        assert_eq!(e.code(), "mcp_unavailable");
        assert_eq!(e.server(), "app");
    }
}
