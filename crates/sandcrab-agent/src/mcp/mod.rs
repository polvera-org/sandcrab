//! A minimal Model Context Protocol client for the streamable HTTP transport, and the
//! executor that puts a server's tools next to the sandbox tools.
//!
//! What it does: `initialize` (and `notifications/initialized`), `tools/list` (paged),
//! `tools/call`; answers as plain JSON or as an SSE stream that carries the answer; the
//! server's session id and protocol version on every later request, with or without a
//! session (stateless servers). A session the server forgot (HTTP 404, or 400 as the
//! TypeScript SDK's example answers) is opened again and the request sent once more. A
//! request of the server that arrives on the stream is answered (`ping`) or refused
//! (method not found), notifications are read and dropped. A call that is cancelled or
//! times out sends `notifications/cancelled`. Closing a session sends the HTTP DELETE.
//!
//! What it does not: the stdio and legacy SSE transports, serving the server's requests
//! (sampling, elicitation, roots), the listening GET stream (a changed tool list is only
//! noticed when its notification arrives on an answer's stream, and is not applied),
//! resuming a broken SSE stream (`Last-Event-ID`), OAuth.
//!
//! The headers a server is configured with (a bearer token) are sent and nothing else is
//! done with them: they are in no `Debug` output, no error and no log line, and text that
//! leaves this module is scrubbed of their values ([`HttpServer::scrub`]).

mod client;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sandcrab_sdk::ToolError;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub use self::client::{
    McpClient, McpError, RemoteTool, ServerMessage, SseReader, answer_to_server, classify,
    session_is_gone, sse_response,
};
use crate::engine::{CancelToken, ExecutorInfo, IdleStop, ToolExecutor};

/// Longest tool result text given to the model.
pub const RESULT_TEXT_MAX: usize = 64 * 1024;
/// Longest tool description kept.
pub const DESCRIPTION_MAX: usize = 4 * 1024;
/// Most tools taken from one server.
pub const MAX_TOOLS_PER_SERVER: usize = 128;
/// Longest tool name the model APIs accept (`[a-zA-Z0-9_-]{1,64}`).
pub const TOOL_NAME_MAX: usize = 64;
/// Longest server part of a tool name; a longer server name is cut and marked.
const SERVER_PART_MAX: usize = 24;
/// Longest note about a schema that was simplified, added to the tool's description.
const SCHEMA_NOTE_MAX: usize = 2 * 1024;
/// Largest `inputSchema` of one tool (as JSON text) that is given to the model. A larger one
/// is replaced by an object without constraints and a note in the description.
pub const SCHEMA_MAX: usize = 16 * 1024;
/// Most bytes of tool definitions (descriptions and schemas) that the MCP servers of one
/// session may add to every model request. Tools past it are still offered, with a short
/// description and no schema.
pub const DEFINITIONS_TOTAL_MAX: usize = 256 * 1024;
/// What is left of a description once [`DEFINITIONS_TOTAL_MAX`] is used up.
const DESCRIPTION_MIN: usize = 256;
/// Most MCP tools one session offers, over all its servers.
pub const MAX_TOOLS_PER_SESSION: usize = 256;
/// Longest tool name (in characters) a server may list. The protocol asks for 1 to 128
/// characters; a tool with a longer name, or with control characters in it, is left out:
/// the name is shown to the user, unchanged, when a call asks for approval.
pub const REMOTE_NAME_MAX: usize = 128;

/// How long connecting to a session's servers (`initialize` and `tools/list`) may take.
/// The servers are connected at the same time, so this bounds the whole step.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one `tools/call` may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Why a call was given up, as the server is told.
const STOP_CANCELLED: &str = "the turn was cancelled";
const STOP_TIMEOUT: &str = "no answer in time";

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

/// The first 8 hex digits of the SHA-256 of `s`: what tells two names apart that look the
/// same once sanitized or cut.
fn mark(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(8);
    for b in &digest[..4] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// `clean` (already sanitized, so ASCII) cut to `max` bytes, the last 9 of them `_` and the
/// mark of `original`.
fn cut_and_mark(clean: &str, original: &str, max: usize) -> String {
    let keep = max.saturating_sub(9).min(clean.len());
    format!("{}_{}", clean[..keep].trim_end_matches('_'), mark(original))
}

/// The server part of a tool name: the sanitized name, cut and marked when it is longer
/// than 24 characters.
#[must_use]
pub fn server_part(server: &str) -> String {
    let clean = sanitize(server);
    if clean.len() <= SERVER_PART_MAX {
        clean
    } else {
        cut_and_mark(&clean, server, SERVER_PART_MAX)
    }
}

/// The name a server's tool has for the model, `mcp__<server>__<tool>`, when nothing
/// stands in the way: see [`exposed_names`] for the names of a whole server.
#[must_use]
pub fn exposed_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", server_part(server), sanitize(tool))
}

/// The names the tools of one server have for the model, in the order given:
/// `mcp__<server>__<tool>`, each part reduced to `[A-Za-z0-9_-]` and the whole at most
/// [`TOOL_NAME_MAX`] characters, which is what every model API takes.
///
/// A name does not depend on the order of the list or on what else a session has, so a
/// stored conversation finds its tools again:
/// - a tool whose name needed no change keeps it;
/// - a tool whose name was changed and is then the same as another tool's (`send.message`
///   next to `send_message`) gets `_` and 8 hex digits of the SHA-256 of its real name;
/// - a name that is too long is cut and marked the same way.
#[must_use]
pub fn exposed_names(server: &str, tools: &[&str]) -> Vec<String> {
    let prefix = format!("mcp__{}__", server_part(server));
    let room = TOOL_NAME_MAX - prefix.len();
    let clean: Vec<String> = tools.iter().map(|t| sanitize(t)).collect();
    let mut count: HashMap<&str, usize> = HashMap::new();
    for c in &clean {
        *count.entry(c.as_str()).or_default() += 1;
    }
    tools
        .iter()
        .zip(&clean)
        .map(|(tool, clean)| {
            let shared = count[clean.as_str()] > 1 && clean.as_str() != *tool;
            if shared || clean.len() > room {
                format!("{prefix}{}", cut_and_mark(clean, tool, room))
            } else {
                format!("{prefix}{clean}")
            }
        })
        .collect()
}

/// A tool's `inputSchema` as a model API takes it, and what was taken out of it (to be
/// said in the tool's description instead).
///
/// The schema is passed through as the server wrote it, with these exceptions, each of
/// which makes at least one model API refuse the whole request, not just the tool:
/// - the top level must be `"type": "object"`: anything else becomes an object without
///   constraints;
/// - `anyOf`, `oneOf`, `allOf`, `not` and `enum` at the top level are removed (Anthropic and
///   OpenAI refuse them there); the properties of the variants are offered, none required;
/// - `$schema` is removed (some OpenAI-compatible servers refuse unknown `$` keywords);
/// - `properties` is always present (some require it).
#[must_use]
pub fn model_schema(schema: &Value) -> (Value, Option<String>) {
    let open = || json!({"type": "object", "properties": {}});
    let Some(input) = schema.as_object() else {
        return (open(), None);
    };
    match input.get("type") {
        None => {}
        Some(Value::String(t)) if t == "object" => {}
        Some(_) => {
            return (
                open(),
                Some(clip(&format!("Input schema: {schema}"), SCHEMA_NOTE_MAX)),
            );
        }
    }
    let mut out = input.clone();
    out.remove("$schema");
    out.insert("type".into(), json!("object"));
    let mut properties = match out.remove("properties") {
        Some(Value::Object(p)) => p,
        _ => Map::new(),
    };
    let mut removed = Map::new();
    for key in ["anyOf", "oneOf", "allOf", "not", "enum"] {
        let Some(v) = out.remove(key) else { continue };
        for variant in v.as_array().map(Vec::as_slice).unwrap_or_default() {
            for (name, p) in variant["properties"].as_object().into_iter().flatten() {
                properties.entry(name.clone()).or_insert_with(|| p.clone());
            }
        }
        removed.insert(key.into(), v);
    }
    let note = (!removed.is_empty()).then(|| {
        // What every variant asked for can no longer be said by `required`.
        out.remove("required");
        out.remove("additionalProperties");
        clip(
            &format!("The input must also satisfy: {}", Value::Object(removed)),
            SCHEMA_NOTE_MAX,
        )
    });
    out.insert("properties".into(), Value::Object(properties));
    (Value::Object(out), note)
}

/// May a tool with this name be offered? See [`REMOTE_NAME_MAX`].
#[must_use]
pub fn acceptable_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= REMOTE_NAME_MAX
        && !name.chars().any(char::is_control)
}

/// What one tool adds to every model request, within what is left of the session's
/// `budget` (bytes, reduced by what is used): its description and schema as the model gets
/// them. Everything a server wrote is cut or left out here, with a mark that says so:
/// the description at [`DESCRIPTION_MAX`], the note about a simplified schema at
/// [`SCHEMA_NOTE_MAX`], the schema at [`SCHEMA_MAX`] (replaced, not cut: half a schema is
/// not a schema).
#[must_use]
pub fn bounded_definition(
    server: &HttpServer,
    tool: &RemoteTool,
    budget: &mut usize,
) -> (String, Value) {
    let open = || json!({"type": "object", "properties": {}});
    let mut description = if tool.description.is_empty() {
        format!("Tool `{}` of the MCP server `{}`.", tool.name, server.name)
    } else {
        clip(&tool.description, DESCRIPTION_MAX)
    };
    let (mut schema, note) = model_schema(&tool.input_schema);
    if let Some(note) = note {
        description.push('\n');
        description.push_str(&note);
    }
    // A header value quoted in a schema is scrubbed like one quoted in a description.
    let mut text = schema.to_string();
    let scrubbed = server.scrub(&text);
    if scrubbed != text {
        schema = serde_json::from_str(&scrubbed).unwrap_or_else(|_| open());
        text = schema.to_string();
    }
    let left_out = if text.len() > SCHEMA_MAX {
        Some(format!(
            "[input schema left out: {} bytes, more than the {SCHEMA_MAX} bytes a tool may \
             have. Pass the arguments its description names.]",
            text.len()
        ))
    } else if text.len() > *budget {
        Some(format!(
            "[input schema left out: the MCP servers of this session list more than \
             {DEFINITIONS_TOTAL_MAX} bytes of tool definitions.]"
        ))
    } else {
        None
    };
    if let Some(mark) = left_out {
        schema = open();
        text = schema.to_string();
        description.push('\n');
        description.push_str(&mark);
    }
    *budget = budget.saturating_sub(text.len());
    let mut description = server.scrub(&description);
    if description.len() > *budget {
        description = clip(&description, DESCRIPTION_MIN.min(description.len()));
    }
    *budget = budget.saturating_sub(description.len());
    (description, schema)
}

pub(crate) fn clip(s: &str, max: usize) -> String {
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

/// A server that answered `initialize` and `tools/list`, or why it did not.
type Connected = Result<(McpClient, Vec<RemoteTool>), McpError>;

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

    /// Connect to every server and list its tools, all at the same time: `timeout` bounds
    /// each server and so the whole step. Any server that cannot be reached fails the whole
    /// set: a session that silently lacks the client's tools is worse than none.
    pub async fn connect(servers: &[HttpServer], timeout: Duration) -> Result<Self, McpError> {
        let mut me = Self::none();
        let mut seen: Vec<String> = Vec::new();
        for server in servers {
            let prefix = server_part(&server.name);
            if seen.contains(&prefix) {
                return Err(McpError::Protocol {
                    server: server.name.clone(),
                    message: format!(
                        "another MCP server of this session has the same name (`{prefix}` in \
                         tool names)"
                    ),
                });
            }
            seen.push(prefix);
        }
        let mut pending = tokio::task::JoinSet::new();
        for (index, server) in servers.iter().cloned().enumerate() {
            pending.spawn(async move {
                let name = server.name.clone();
                let connected = tokio::time::timeout(timeout, async {
                    let client = McpClient::connect(server).await?;
                    match client.list_tools().await {
                        Ok(tools) => Ok((client, tools)),
                        Err(e) => {
                            client.close().await;
                            Err(e)
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    Err(McpError::Timeout {
                        server: name,
                        what: format!("connecting ({} s)", timeout.as_secs()),
                    })
                });
                (index, connected)
            });
        }
        let mut connected: Vec<Option<Connected>> = servers.iter().map(|_| None).collect();
        while let Some(done) = pending.join_next().await {
            if let Ok((index, result)) = done {
                connected[index] = Some(result);
            }
        }
        let mut all = Vec::new();
        let mut failed: Option<McpError> = None;
        for (server, result) in servers.iter().zip(connected) {
            match result {
                Some(Ok(pair)) => all.push(pair),
                Some(Err(e)) => failed = failed.or(Some(e)),
                None => {
                    failed = failed.or_else(|| {
                        Some(McpError::Protocol {
                            server: server.name.clone(),
                            message: "connecting was interrupted".into(),
                        })
                    });
                }
            }
        }
        if let Some(e) = failed {
            // No session: the servers that did answer are told so.
            for (client, _) in all {
                tokio::spawn(async move { client.close().await });
            }
            return Err(e);
        }
        let mut budget = DEFINITIONS_TOTAL_MAX;
        for (index, (client, mut tools)) in all.into_iter().enumerate() {
            let server = client.server().clone();
            me.clients.push(Arc::new(client));
            let listed = tools.len();
            tools.retain(|t| acceptable_name(&t.name));
            if tools.len() < listed {
                tracing::warn!(
                    server = %server.name,
                    "{} MCP tool(s) left out: a tool name is at most {REMOTE_NAME_MAX} \
                     characters, without control characters",
                    listed - tools.len()
                );
            }
            if tools.len() > MAX_TOOLS_PER_SERVER {
                tracing::warn!(
                    server = %server.name,
                    "MCP server lists more than {MAX_TOOLS_PER_SERVER} tools; the rest are left out"
                );
                tools.truncate(MAX_TOOLS_PER_SERVER);
            }
            let room = MAX_TOOLS_PER_SESSION.saturating_sub(me.definitions.len());
            if tools.len() > room {
                tracing::warn!(
                    server = %server.name,
                    "the MCP servers of this session list more than {MAX_TOOLS_PER_SESSION} \
                     tools; the rest are left out"
                );
                tools.truncate(room);
            }
            let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
            let exposed = exposed_names(&server.name, &names);
            for (t, exposed) in tools.into_iter().zip(exposed) {
                if me.routes.contains_key(&exposed) {
                    tracing::warn!(
                        server = %server.name,
                        tool = %exposed,
                        "MCP tool left out: the server lists this name twice"
                    );
                    continue;
                }
                let (description, schema) = bounded_definition(&server, &t, &mut budget);
                me.definitions.push(json!({
                    "name": exposed,
                    "description": description,
                    "input_schema": schema,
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
    pub fn server_names(&self) -> Vec<String> {
        self.clients
            .iter()
            .map(|c| c.server().name.clone())
            .collect()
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

    /// The name the model knows → `(server, tool)` as the client configured the server and
    /// as the server lists the tool: what a host needs to recognise its own tool.
    #[must_use]
    pub fn origins(&self) -> HashMap<String, (String, String)> {
        self.routes
            .iter()
            .map(|(exposed, r)| {
                let server = self.clients[r.client].server().name.clone();
                (exposed.clone(), (server, r.name.clone()))
            })
            .collect()
    }

    /// The connected servers, in the order given.
    #[must_use]
    pub fn clients(&self) -> &[Arc<McpClient>] {
        &self.clients
    }

    /// Call the tool the model knows as `exposed`. `None`: not an MCP tool. A failure is a
    /// rendered error the model can read; an MCP server never ends the session.
    ///
    /// When `cancel` fires, or after the call timeout, the answer is no longer waited for:
    /// the server is sent `notifications/cancelled` for the request and this returns at
    /// once (what the server does with the notification is up to it).
    pub async fn call(&self, exposed: &str, input: Value, cancel: &CancelToken) -> Option<Value> {
        let route = self.routes.get(exposed)?;
        let client = &self.clients[route.client];
        let timeout = self.call_timeout;
        let stop = async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => STOP_CANCELLED,
                () = tokio::time::sleep(timeout) => STOP_TIMEOUT,
            }
        };
        let called = client.call_tool(&route.name, input, stop).await;
        if client.take_tools_changed() {
            tracing::info!(
                server = %client.server().name,
                "the MCP server's tool list changed; this session keeps the tools it started with"
            );
        }
        Some(match called {
            Ok(result) => {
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
            Err(McpError::Stopped { reason, .. }) if reason == STOP_CANCELLED => json!({
                "error": {
                    "code": "cancelled",
                    "message": "The turn was cancelled while the MCP server was working; its \
                                answer was not waited for.",
                },
                "cancelled": true,
            }),
            Err(McpError::Stopped { .. }) => json!({"error": {
                "code": "mcp_timeout",
                "message": format!(
                    "MCP server `{}`: no answer to `{}` within {} s",
                    client.server().name,
                    route.name,
                    self.call_timeout.as_secs()
                ),
            }}),
            Err(e) => json!({"error": {"code": e.code(), "message": e.to_string()}}),
        })
    }

    /// End every server's session (HTTP DELETE), in bounded time.
    pub async fn close(&self) {
        let mut closing = tokio::task::JoinSet::new();
        for client in &self.clients {
            let client = client.clone();
            closing.spawn(async move { client.close().await });
        }
        while closing.join_next().await.is_some() {}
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

    /// A cancelled turn stops waiting for an MCP server: the server is told
    /// (`notifications/cancelled`) and the call returns at once.
    async fn dispatch(
        &self,
        name: &str,
        input: Value,
        cancel: CancelToken,
    ) -> Result<Value, ToolError> {
        if !self.mcp.has(name) {
            return self.inner.dispatch(name, input, cancel).await;
        }
        match self.mcp.call(name, input, &cancel).await {
            Some(result) => Ok(result),
            None => Ok(json!({"error": {
                "code": "unknown_tool",
                "message": format!("no MCP tool `{name}` in this session"),
            }})),
        }
    }

    /// The MCP sessions are ended while the sandbox is destroyed, not before it.
    async fn close(&self) -> Result<Option<String>, String> {
        let ((), closed) = tokio::join!(self.mcp.close(), self.inner.close());
        closed
    }

    fn is_lazy(&self) -> bool {
        self.inner.is_lazy()
    }

    /// An MCP call runs on its server: it neither waits for the sandbox nor starts one.
    fn needs_sandbox(&self, name: &str) -> bool {
        !self.mcp.has(name) && self.inner.needs_sandbox(name)
    }

    /// The MCP sessions stay: only the sandbox is idle-stopped.
    async fn stop_idle(&self) -> Result<IdleStop, String> {
        self.inner.stop_idle().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tools of one server, with no connection behind them: routing only.
    fn routes_only(exposed: &[&str]) -> McpTools {
        McpTools {
            clients: Vec::new(),
            routes: exposed
                .iter()
                .map(|e| {
                    let route = Route {
                        client: 0,
                        name: (*e).to_owned(),
                    };
                    ((*e).to_owned(), route)
                })
                .collect(),
            definitions: Vec::new(),
            call_timeout: Duration::from_secs(1),
        }
    }

    /// MCP calls need no sandbox; a lazy sandbox underneath stays lazy and is stopped
    /// through the router (#72).
    #[tokio::test]
    async fn the_router_says_which_calls_need_the_sandbox_and_passes_its_life_on() {
        use crate::engine::exec::fake::FakeExecutor;
        let inner = Arc::new(FakeExecutor::lazy());
        let routed = RoutedExecutor::new(inner.clone(), Arc::new(routes_only(&["mcp__app__x"])));
        assert!(!routed.needs_sandbox("mcp__app__x"));
        assert!(routed.needs_sandbox("bash"));
        assert!(routed.is_lazy());
        assert_eq!(routed.stop_idle().await, Ok(IdleStop::Nothing));
        routed.ready().await.unwrap();
        assert_eq!(
            routed.stop_idle().await,
            Ok(IdleStop::Stopped("fake-sandbox-1".into()))
        );
        assert_eq!((inner.starts(), inner.stops()), (1, 1));
        let eager = RoutedExecutor::new(Arc::new(FakeExecutor::new()), Arc::new(routes_only(&[])));
        assert!(!eager.is_lazy());
        assert_eq!(eager.stop_idle().await, Ok(IdleStop::Nothing));
    }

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

    fn acceptable(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= TOOL_NAME_MAX
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    /// The tool names of the interop fixture (`tests/fixtures/mcp-server`): a dotted name
    /// that is another tool's name once sanitized, a slash and a space, 85 characters.
    #[test]
    fn every_tool_of_a_server_gets_a_name_of_its_own_that_the_model_apis_take() {
        let long = format!("long_{}", "n".repeat(80));
        let tools = [
            "echo",
            "send.message",
            "send_message",
            "files/read all",
            long.as_str(),
            "send/message",
        ];
        let names = exposed_names("app", &tools);
        assert_eq!(names[0], "mcp__app__echo");
        // The name that needed no change keeps it; the ones that did are marked.
        assert_eq!(names[2], "mcp__app__send_message");
        assert_eq!(
            names[1],
            format!("mcp__app__send_message_{}", mark("send.message"))
        );
        assert_eq!(
            names[5],
            format!("mcp__app__send_message_{}", mark("send/message"))
        );
        assert_eq!(names[3], "mcp__app__files_read_all");
        assert_eq!(names[4].len(), TOOL_NAME_MAX);
        assert!(names[4].starts_with("mcp__app__long_nnnn") && names[4].ends_with(&mark(&long)));
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        for n in &names {
            assert!(acceptable(n), "{n}");
            // Still `mcp__<server>__<tool>` for whoever splits it.
            let (server, tool) = crate::acp::map::mcp_parts(n).unwrap();
            assert_eq!(server, "app");
            assert!(!tool.is_empty() && !tool.contains("__"));
        }
        // The same names whatever the order: a stored conversation finds its tools again.
        let mut reversed = tools;
        reversed.reverse();
        let mut again = exposed_names("app", &reversed);
        again.reverse();
        assert_eq!(names, again);

        // A long server name leaves room for the tool.
        let server = "the-application-with-a-very-long-name.example";
        let names = exposed_names(server, &["echo", long.as_str()]);
        assert!(names.iter().all(|n| acceptable(n)), "{names:?}");
        assert_eq!(
            names[0],
            format!("mcp__the-application_{}__echo", mark(server))
        );
        assert_eq!(server_part(server).len(), SERVER_PART_MAX);
        assert_eq!(server_part("app"), "app");
    }

    #[test]
    fn schemas_are_passed_through_except_where_a_model_api_would_refuse_the_request() {
        // As the server wrote it: nested keywords, `required`, `additionalProperties`.
        let plain = json!({
            "type": "object",
            "properties": {"to": {"type": "string", "format": "email"}, "n": {"anyOf": [{"type": "integer"}, {"type": "null"}]}},
            "required": ["to"],
            "additionalProperties": false,
        });
        assert_eq!(model_schema(&plain), (plain.clone(), None));
        // As zod emits an empty object: `$schema`, no properties.
        let (s, note) = model_schema(&json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "additionalProperties": false,
        }));
        assert_eq!(
            s,
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        );
        assert_eq!(note, None);
        // A union at the top: the variants' properties, none required, and a note.
        let (s, note) = model_schema(&json!({
            "type": "object",
            "anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]},
            ],
        }));
        assert_eq!(
            s,
            json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "string"}}})
        );
        let note = note.unwrap();
        assert!(
            note.starts_with("The input must also satisfy: {\"anyOf\":["),
            "{note}"
        );
        // Not an object at all.
        for bad in [json!(null), json!(true), json!("x"), json!([])] {
            assert_eq!(
                model_schema(&bad).0,
                json!({"type": "object", "properties": {}})
            );
        }
        let (s, note) = model_schema(&json!({"type": "string"}));
        assert_eq!(s, json!({"type": "object", "properties": {}}));
        assert!(note.unwrap().contains("\"string\""));
        // No `type`: it is an object.
        assert_eq!(
            model_schema(&json!({"properties": {"a": {}}})).0,
            json!({"type": "object", "properties": {"a": {}}})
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
