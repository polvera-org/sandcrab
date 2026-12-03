//! A minimal Model Context Protocol client for the streamable HTTP transport, and the
//! executor that puts a server's tools next to the sandbox tools.
//!
//! What it does: `initialize` (and `notifications/initialized`), `tools/list` (paged),
//! `tools/call`; answers as plain JSON or as an SSE stream that carries the answer;
//! the server's session id and protocol version on every later request.
//!
//! What it does not: the stdio and legacy SSE transports, the server's own requests
//! (sampling, elicitation, roots), the listening GET stream (so no `tools/list_changed`),
//! resuming a broken SSE stream (`Last-Event-ID`), opening a new session when the server
//! forgets this one (HTTP 404), OAuth.
//!
//! The headers a server is configured with (a bearer token) are sent and nothing else is
//! done with them: they are in no `Debug` output, no error and no log line, and text that
//! leaves this module is scrubbed of their values ([`HttpServer::scrub`]).

mod client;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_sdk::ToolError;
use serde_json::{Value, json};

pub use self::client::{McpClient, McpError, RemoteTool, sse_response};
use crate::engine::{CancelToken, ExecutorInfo, ToolExecutor};

/// Longest tool result text given to the model.
pub const RESULT_TEXT_MAX: usize = 64 * 1024;
/// Longest tool description kept.
pub const DESCRIPTION_MAX: usize = 4 * 1024;
/// Most tools taken from one server.
pub const MAX_TOOLS_PER_SERVER: usize = 128;
/// Longest tool name the model API accepts.
const TOOL_NAME_MAX: usize = 64;

/// How long connecting to a server (`initialize` and `tools/list`) may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one `tools/call` may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// An MCP server reached over streamable HTTP.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpServer {
    pub name: String,
    pub url: String,
    headers: Vec<(String, String)>,
}

impl std::fmt::Debug for HttpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("HttpServer")
            .field("name", &self.name)
            .field("url", &self.safe_url())
            .field("headers", &names)
            .finish()
    }
}

impl HttpServer {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            headers,
        }
    }

    /// An entry of ACP's `mcpServers`: `{type: "http", name, url, headers: [{name, value}]}`.
    /// Other transports are refused, by name.
    pub fn from_acp(v: &Value) -> Result<Self, String> {
        let name = v["name"].as_str().unwrap_or("").to_owned();
        let shown = if name.is_empty() { "(unnamed)" } else { &name };
        match v["type"].as_str() {
            Some("http") => {}
            Some(other) => {
                return Err(format!(
                    "MCP server `{shown}`: transport `{other}` is not supported (only `http`)"
                ));
            }
            None => {
                return Err(format!(
                    "MCP server `{shown}`: stdio servers are not supported (only `http`): this \
                     agent starts no program outside its sandbox"
                ));
            }
        }
        if name.is_empty() {
            return Err("an MCP server needs a `name`".into());
        }
        let url = v["url"].as_str().unwrap_or("");
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(format!(
                "MCP server `{name}`: `url` must be an http or https URL"
            ));
        }
        let mut headers = Vec::new();
        for h in v["headers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            match (h["name"].as_str(), h["value"].as_str()) {
                (Some(k), Some(val)) if !k.is_empty() => {
                    headers.push((k.to_owned(), val.to_owned()))
                }
                _ => {
                    return Err(format!(
                        "MCP server `{name}`: a header needs a `name` and a `value`"
                    ));
                }
            }
        }
        Ok(Self::new(name, url, headers))
    }

    pub(crate) fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The URL without user info, query or fragment: what may be shown.
    #[must_use]
    pub fn safe_url(&self) -> String {
        let (scheme, rest) = self.url.split_once("://").unwrap_or(("", &self.url));
        let rest = rest.split(['?', '#']).next().unwrap_or("");
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let host = authority.rsplit('@').next().unwrap_or("");
        format!("{scheme}://{host}{path}")
    }

    /// `text` with every configured header value (and its token part, after a scheme such
    /// as `Bearer `) replaced. Values shorter than 8 bytes are not secrets worth the false
    /// positives.
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (_, value) in &self.headers {
            let token = value.rsplit(' ').next().unwrap_or(value);
            for secret in [value.as_str(), token] {
                if secret.len() >= 8 && out.contains(secret) {
                    out = out.replace(secret, "[redacted]");
                }
            }
        }
        out
    }
}

/// `s` as part of a tool name: `[A-Za-z0-9_-]`, no `__` (the separator), not empty.
#[must_use]
pub fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while out.contains("__") {
        out = out.replace("__", "_");
    }
    let out = out.trim_matches('_');
    if out.is_empty() {
        "x".into()
    } else {
        out.to_owned()
    }
}

/// The name a server's tool has for the model: `mcp__<server>__<tool>`.
#[must_use]
pub fn exposed_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", sanitize(server), sanitize(tool))
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[truncated: {} of {} bytes shown]",
        &s[..end],
        end,
        s.len()
    )
}

/// A `tools/call` result as a tool result for the model: `{"content": <text>}`, or a
/// rendered error when the server says the call failed. Text is capped at
/// [`RESULT_TEXT_MAX`]; content that is not text is named, not included.
#[must_use]
pub fn tool_result(result: &Value) -> Value {
    let mut parts: Vec<String> = Vec::new();
    for c in result["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match c["type"].as_str() {
            Some("text") => parts.push(c["text"].as_str().unwrap_or("").to_owned()),
            Some("resource") => {
                let r = &c["resource"];
                match r["text"].as_str() {
                    Some(t) => parts.push(t.to_owned()),
                    None => parts.push(format!(
                        "[resource {} not shown]",
                        r["uri"].as_str().unwrap_or("")
                    )),
                }
            }
            Some("resource_link") => {
                parts.push(format!(
                    "[resource link: {}]",
                    c["uri"].as_str().unwrap_or("")
                ));
            }
            Some(kind) => parts.push(format!(
                "[{kind} content not shown{}]",
                c["mimeType"]
                    .as_str()
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default()
            )),
            None => {}
        }
    }
    let mut text = parts.join("\n");
    if text.is_empty()
        && let Some(s) = result.get("structuredContent").filter(|s| !s.is_null())
    {
        text = s.to_string();
    }
    let text = clip(&text, RESULT_TEXT_MAX);
    if result["isError"] == true {
        let message = if text.is_empty() {
            "the tool reported an error".to_owned()
        } else {
            text
        };
        return json!({"error": {"code": "mcp_tool_error", "message": message}});
    }
    json!({"content": text})
}

struct Route {
    client: usize,
    /// The tool's name on its server.
    name: String,
}

/// The tools of a session's MCP servers.
pub struct McpTools {
    clients: Vec<Arc<McpClient>>,
    routes: HashMap<String, Route>,
    definitions: Vec<Value>,
    call_timeout: Duration,
}

impl std::fmt::Debug for McpTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTools")
            .field("tools", &self.names())
            .finish_non_exhaustive()
    }
}

impl McpTools {
    /// No server, no tool.
    #[must_use]
    pub fn none() -> Self {
        Self {
            clients: Vec::new(),
            routes: HashMap::new(),
            definitions: Vec::new(),
            call_timeout: CALL_TIMEOUT,
        }
    }

    /// Connect to every server and list its tools. Any server that cannot be reached fails
    /// the whole set: a session that silently lacks the client's tools is worse than none.
    pub async fn connect(servers: &[HttpServer], timeout: Duration) -> Result<Self, McpError> {
        let mut me = Self::none();
        let mut seen: Vec<String> = Vec::new();
        for server in servers {
            let prefix = sanitize(&server.name);
            if seen.contains(&prefix) {
                return Err(McpError::Protocol {
                    server: server.name.clone(),
                    message: "another MCP server of this session has the same name".into(),
                });
            }
            seen.push(prefix);
            let connected = tokio::time::timeout(timeout, async {
                let client = McpClient::connect(server.clone()).await?;
                let tools = client.list_tools().await?;
                Ok::<_, McpError>((client, tools))
            })
            .await;
            let (client, tools) = match connected {
                Ok(r) => r?,
                Err(_) => {
                    return Err(McpError::Timeout {
                        server: server.name.clone(),
                        what: "connecting".into(),
                    });
                }
            };
            let index = me.clients.len();
            me.clients.push(Arc::new(client));
            for (n, t) in tools.into_iter().enumerate() {
                let exposed = exposed_name(&server.name, &t.name);
                if n >= MAX_TOOLS_PER_SERVER {
                    tracing::warn!(
                        server = %server.name,
                        "MCP server lists more than {MAX_TOOLS_PER_SERVER} tools; the rest are left out"
                    );
                    break;
                }
                if exposed.len() > TOOL_NAME_MAX || me.routes.contains_key(&exposed) {
                    tracing::warn!(
                        server = %server.name,
                        tool = %exposed,
                        "MCP tool left out: its name is too long or already taken"
                    );
                    continue;
                }
                let description = if t.description.is_empty() {
                    format!("Tool `{}` of the MCP server `{}`.", t.name, server.name)
                } else {
                    clip(&t.description, DESCRIPTION_MAX)
                };
                me.definitions.push(json!({
                    "name": exposed,
                    "description": description,
                    "input_schema": t.input_schema,
                }));
                me.routes.insert(
                    exposed,
                    Route {
                        client: index,
                        name: t.name,
                    },
                );
            }
        }
        Ok(me)
    }

    #[must_use]
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// Tool definitions in the model API's shape, in the servers' order.
    #[must_use]
    pub fn definitions(&self) -> &[Value] {
        &self.definitions
    }

    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.definitions
            .iter()
            .filter_map(|d| d["name"].as_str().map(str::to_owned))
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    /// Whether `exposed` is one of these servers' tools.
    #[must_use]
    pub fn has(&self, exposed: &str) -> bool {
        self.routes.contains_key(exposed)
    }

    /// Call the tool the model knows as `exposed`. `None`: not an MCP tool. A failure is a
    /// rendered error the model can read; an MCP server never ends the session.
    pub async fn call(&self, exposed: &str, input: Value) -> Option<Value> {
        let route = self.routes.get(exposed)?;
        let client = &self.clients[route.client];
        let called = tokio::time::timeout(self.call_timeout, client.call_tool(&route.name, input));
        Some(match called.await {
            Ok(Ok(result)) => {
                let mut v = tool_result(&result);
                let field = if v.get("error").is_some() {
                    &mut v["error"]["message"]
                } else {
                    &mut v["content"]
                };
                if let Some(text) = field.as_str() {
                    *field = json!(client.server().scrub(text));
                }
                v
            }
            Ok(Err(e)) => json!({"error": {"code": e.code(), "message": e.to_string()}}),
            Err(_) => json!({"error": {
                "code": "mcp_timeout",
                "message": format!(
                    "MCP server `{}`: no answer to `{}` within {} s",
                    client.server().name,
                    route.name,
                    self.call_timeout.as_secs()
                ),
            }}),
        })
    }
}

/// Sends MCP tool calls to their server and every other call to `inner` (the sandbox).
pub struct RoutedExecutor {
    inner: Arc<dyn ToolExecutor>,
    mcp: Arc<McpTools>,
}

impl std::fmt::Debug for RoutedExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutedExecutor")
            .field("mcp", &self.mcp)
            .finish_non_exhaustive()
    }
}

impl RoutedExecutor {
    #[must_use]
    pub fn new(inner: Arc<dyn ToolExecutor>, mcp: Arc<McpTools>) -> Self {
        Self { inner, mcp }
    }
}

#[async_trait]
impl ToolExecutor for RoutedExecutor {
    async fn ready(&self) -> Result<ExecutorInfo, String> {
        self.inner.ready().await
    }

    /// A cancelled turn stops waiting for an MCP server: the HTTP request is dropped (the
    /// server may still finish what it started; MCP has no way here to take it back).
    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        let called = tokio::select! {
            biased;
            () = cancel.cancelled(), if self.mcp.has(name) => {
                return Ok(json!({
                    "error": {
                        "code": "cancelled",
                        "message": "The turn was cancelled while the MCP server was working; \
                                    its answer was not waited for.",
                    },
                    "cancelled": true,
                }));
            }
            r = self.mcp.call(name, input.clone()) => r,
        };
        match called {
            Some(result) => Ok(result),
            None => self.inner.dispatch(name, input, cancel).await,
        }
    }

    async fn close(&self) -> Result<Option<String>, String> {
        self.inner.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_are_read_from_acp_and_never_show_their_headers() {
        let v = json!({
            "type": "http",
            "name": "app",
            "url": "http://user:pw@127.0.0.1:4421/mcp?key=sekrit-query#frag",
            "headers": [{"name": "Authorization", "value": "Bearer tok-0123456789abcdef"}],
        });
        let s = HttpServer::from_acp(&v).unwrap();
        assert_eq!(s.name, "app");
        assert_eq!(s.safe_url(), "http://127.0.0.1:4421/mcp");
        let shown = format!("{s:?}");
        assert!(
            shown.contains("Authorization") && shown.contains("127.0.0.1:4421/mcp"),
            "{shown}"
        );
        for secret in ["tok-0123456789abcdef", "Bearer", "sekrit", "pw@"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert_eq!(
            s.scrub("got Bearer tok-0123456789abcdef and tok-0123456789abcdef again"),
            "got [redacted] and [redacted] again"
        );

        let e = HttpServer::from_acp(&json!({"name": "x", "command": "/bin/x", "args": []}))
            .unwrap_err();
        assert!(e.contains("stdio"), "{e}");
        let e = HttpServer::from_acp(&json!({"type": "sse", "name": "x", "url": "http://a"}))
            .unwrap_err();
        assert!(e.contains("`sse` is not supported"), "{e}");
        for bad in [
            json!({"type": "http", "url": "http://a"}),
            json!({"type": "http", "name": "x", "url": "ftp://a"}),
            json!({"type": "http", "name": "x", "url": "http://a", "headers": [{"name": "A"}]}),
        ] {
            assert!(HttpServer::from_acp(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_are_safe_for_the_model_api() {
        assert_eq!(
            exposed_name("app", "send_message"),
            "mcp__app__send_message"
        );
        assert_eq!(exposed_name("my app!", "a.b/c"), "mcp__my_app__a_b_c");
        assert_eq!(exposed_name("a__b", "__x__y__"), "mcp__a_b__x_y");
        assert_eq!(sanitize("§§"), "x");
        assert_eq!(
            crate::acp::map::mcp_parts(&exposed_name("a__b", "c__d")),
            Some(("a_b", "c_d"))
        );
    }

    #[test]
    fn results_are_text_capped_and_errors_are_errors() {
        let r = tool_result(&json!({"content": [
            {"type": "text", "text": "one"},
            {"type": "image", "data": "AAAA", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "two"}},
        ]}));
        assert_eq!(
            r,
            json!({"content": "one\n[image content not shown (image/png)]\ntwo"})
        );
        let r =
            tool_result(&json!({"content": [{"type": "text", "text": "nope"}], "isError": true}));
        assert_eq!(
            r,
            json!({"error": {"code": "mcp_tool_error", "message": "nope"}})
        );
        assert!(sandcrab_sdk::is_tool_error(&r));
        let r = tool_result(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert_eq!(r, json!({"content": "{\"n\":1}"}));
        let big = "x".repeat(RESULT_TEXT_MAX * 2);
        let r = tool_result(&json!({"content": [{"type": "text", "text": big}]}));
        let text = r["content"].as_str().unwrap();
        assert!(text.len() < RESULT_TEXT_MAX + 100 && text.contains("[truncated:"));
    }
}
