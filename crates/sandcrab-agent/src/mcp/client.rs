//! One MCP server over streamable HTTP: JSON-RPC requests as POSTs, answers as JSON or SSE.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use super::HttpServer;

/// The protocol revision asked for; the server's answer is what later requests name.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Largest response body read.
const BODY_MAX: usize = 8 * 1024 * 1024;
/// Most `tools/list` pages followed.
const MAX_PAGES: usize = 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
}

impl McpError {
    /// Stable code for a tool result.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Http { .. } | Self::Transport { .. } | Self::Timeout { .. } => "mcp_unavailable",
            Self::Protocol { .. } => "mcp_protocol_error",
            Self::Rpc { .. } => "mcp_error",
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

/// The JSON-RPC answer to request `id` in an SSE body, once its event is complete.
/// Events are separated by a blank line; an event's `data:` lines are joined by newlines.
/// Other messages on the stream (the server's notifications and requests) are skipped.
#[must_use]
pub fn sse_response(body: &str, id: u64) -> Option<Value> {
    let normalized = body.replace("\r\n", "\n");
    let mut events: Vec<&str> = normalized.split("\n\n").collect();
    // What follows the last blank line is an event still being received.
    events.pop();
    for event in events {
        let data: Vec<&str> = event
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|d| d.strip_prefix(' ').unwrap_or(d))
            .collect();
        if data.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&data.join("\n")) else {
            continue;
        };
        if v["id"].as_u64() == Some(id) && (v.get("result").is_some() || v.get("error").is_some()) {
            return Some(v);
        }
    }
    None
}

/// A connected (initialized) server.
pub struct McpClient {
    http: reqwest::Client,
    server: HttpServer,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next_id: AtomicU64,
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
        };
        let init = me
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "crabagent", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        let version = init["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION);
        *me.protocol.lock().expect("lock") = Some(version.to_owned());
        me.post(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            None,
        )
        .await?;
        Ok(me)
    }

    #[must_use]
    pub fn server(&self) -> &HttpServer {
        &self.server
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

    /// POST one message. With `want`, wait for the answer to that request id (a JSON body,
    /// or the matching event of an SSE stream) and return it.
    async fn post(&self, message: &Value, want: Option<u64>) -> Result<Option<Value>, McpError> {
        let body = serde_json::to_vec(message).map_err(|e| self.protocol(e.to_string()))?;
        let mut req = self
            .http
            .post(&self.server.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body);
        for (k, v) in self.server.headers() {
            req = req.header(k, v);
        }
        if let Some(s) = self.session.lock().expect("lock").as_deref() {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(p) = self.protocol.lock().expect("lock").as_deref() {
            req = req.header("MCP-Protocol-Version", p);
        }
        let mut resp = req.send().await.map_err(|e| self.transport(&e))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(McpError::Http {
                server: self.server.name.clone(),
                url: self.server.safe_url(),
                status: status.as_u16(),
            });
        }
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session.lock().expect("lock") = Some(s.to_owned());
        }
        let Some(id) = want else {
            return Ok(None);
        };
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.trim_start().starts_with("text/event-stream"));
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            let chunk = resp.chunk().await.map_err(|e| self.transport(&e))?;
            let done = chunk.is_none();
            if let Some(c) = chunk {
                if bytes.len() + c.len() > BODY_MAX {
                    return Err(
                        self.protocol(format!("the response is larger than {BODY_MAX} bytes"))
                    );
                }
                bytes.extend_from_slice(&c);
            }
            if sse {
                // Only whole events are read, so a split UTF-8 sequence is never decoded.
                let mut text = String::from_utf8_lossy(&bytes).into_owned();
                if done {
                    text.push_str("\n\n");
                }
                if let Some(v) = sse_response(&text, id) {
                    // Dropping the response closes the stream.
                    return Ok(Some(v));
                }
            }
            if done {
                break;
            }
        }
        if sse {
            return Err(self.protocol("the event stream ended without the answer"));
        }
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|_| self.protocol("the response is not JSON"))?;
        if v["id"].as_u64() != Some(id) {
            return Err(self.protocol("the response answers another request"));
        }
        Ok(Some(v))
    }

    /// One request; the `result` of its answer.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let answer = self
            .post(&message, Some(id))
            .await?
            .ok_or_else(|| self.protocol("no answer"))?;
        if let Some(e) = answer.get("error").filter(|e| !e.is_null()) {
            return Err(McpError::Rpc {
                server: self.server.name.clone(),
                code: e["code"].as_i64().unwrap_or(0),
                message: self.server.scrub(e["message"].as_str().unwrap_or("error")),
            });
        }
        Ok(answer["result"].clone())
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
                let schema = match &t["inputSchema"] {
                    s @ Value::Object(_) => s.clone(),
                    _ => json!({"type": "object"}),
                };
                out.push(RemoteTool {
                    name: name.to_owned(),
                    description: t["description"].as_str().unwrap_or("").to_owned(),
                    input_schema: schema,
                });
            }
            cursor = page["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// `tools/call`; the raw result (`content`, `isError`, `structuredContent`).
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        let arguments = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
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
    }
}
