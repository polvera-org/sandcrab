//! Engine events → ACP `session/update`s, turn outcomes → `session/prompt` answers, tool
//! calls → what a client shows and decides on (kind, title, locations, diffs).
//!
//! No I/O and no clock: the same events give the same updates. [`Mapper`] holds the little
//! state a stream needs (which calls were announced, the message counter, usage so far).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use super::rpc::{AUTH_REQUIRED, INTERNAL_ERROR, RpcError};
use crate::cost::UsageTotals;
#[cfg(test)]
use crate::engine::ContextUsage;
use crate::engine::{CompactReason, EventKind, TurnOutcome};
use crate::llm::{ErrorClass, Usage};
use crate::tools::{ToolOutcome, summarize_call, summarize_result};

/// Longest string kept in a `rawInput` (a file body is also sent as a diff).
pub const RAW_INPUT_STRING_MAX: usize = 32 * 1024;
/// Longest string kept in a `rawOutput`.
pub const RAW_OUTPUT_STRING_MAX: usize = 4 * 1024;
/// Longest text of one tool call content item (command output).
pub const CONTENT_TEXT_MAX: usize = 16 * 1024;
/// Longest `oldText` / `newText` of a diff.
pub const DIFF_TEXT_MAX: usize = 64 * 1024;

/// A session mode: who decides whether a tool call that changes something runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The client is asked (`session/request_permission`) before every such call.
    Ask,
    /// Such calls run without asking.
    Auto,
}

impl Mode {
    pub const ALL: [Self; 2] = [Self::Ask, Self::Auto];

    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }

    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Auto => "Auto",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Ask => {
                "Ask before running commands and before writing, editing, deleting or moving \
                 files; reading and searching never ask"
            }
            Self::Auto => "Run every tool call in the sandbox without asking",
        }
    }
}

/// Sandbox tools that change nothing: they never ask.
const READ_ONLY_TOOLS: [&str; 8] = [
    "tool_search",
    "file_read",
    "list_dir",
    "glob",
    "grep",
    "process_poll",
    "process_list",
    "download",
];

/// Does `tool` ask for permission in `mode`? Everything that is not known to be read-only
/// does in [`Mode::Ask`]: commands (`bash`, `process_start`, `process_stdin`,
/// `process_kill`), file changes (`file_write`, `file_edit`, `file_delete`, `file_move`,
/// `upload`), and every MCP tool, whose effect this side cannot know.
#[must_use]
pub fn asks_permission(mode: Mode, tool: &str) -> bool {
    mode == Mode::Ask && !READ_ONLY_TOOLS.contains(&tool)
}

/// `mcp__<server>__<tool>` → `(server, tool)`: the two parts as they are in the name the
/// model uses, which is not always what the server and the tool are called ([`McpNames`]).
#[must_use]
pub fn mcp_parts(tool: &str) -> Option<(&str, &str)> {
    tool.strip_prefix("mcp__")?.split_once("__")
}

/// What the MCP tools of a session are really called: the name the model uses →
/// `(server, tool)`, the server as the client named it in `mcpServers` and the tool as its
/// server lists it. A model API takes fewer characters than MCP does, so `send.message` of
/// `my app` reaches the model as `mcp__my_app__send_message`; a client that looks for its
/// own tool needs the real names.
#[derive(Debug, Clone, Default)]
pub struct McpNames(Arc<HashMap<String, (String, String)>>);

impl McpNames {
    #[must_use]
    pub fn new(origins: HashMap<String, (String, String)>) -> Self {
        Self(Arc::new(origins))
    }

    /// `(server, tool)` of the tool the model calls `tool`. For a tool this session does
    /// not have (a call in a stored conversation), the parts of the name itself.
    #[must_use]
    pub fn parts<'a>(&'a self, tool: &'a str) -> Option<(&'a str, &'a str)> {
        match self.0.get(tool) {
            Some((server, name)) => Some((server.as_str(), name.as_str())),
            None => mcp_parts(tool),
        }
    }
}

/// The ACP tool kind of a tool.
#[must_use]
pub fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "bash" | "process_start" | "process_stdin" | "process_kill" | "process_poll"
        | "process_list" => "execute",
        "file_read" | "list_dir" | "download" => "read",
        "file_write" | "file_edit" | "upload" => "edit",
        "file_delete" => "delete",
        "file_move" => "move",
        "tool_search" | "glob" | "grep" => "search",
        _ => "other",
    }
}

/// What the call does, in one line.
#[must_use]
pub fn tool_title(tool: &str, input: &Value) -> String {
    if let Some((server, name)) = mcp_parts(tool) {
        return format!("{server}: {name}");
    }
    let what = summarize_call(tool, input);
    let verb = match tool {
        "bash" | "process_start" => return what,
        "file_read" => "Read",
        "file_write" if input["append"] == true => "Append to",
        "file_write" => "Write",
        "file_edit" => "Edit",
        "file_delete" => "Delete",
        "file_move" => "Move",
        "list_dir" => "List",
        "glob" => "Find",
        "grep" => "Search",
        "process_poll" => "Poll process",
        "process_stdin" => "Write to process",
        "process_kill" => "Stop process",
        "process_list" => return "List processes".into(),
        "upload" => "Upload",
        "download" => "Download",
        other => other,
    };
    if what.is_empty() {
        verb.to_owned()
    } else {
        format!("{verb} {what}")
    }
}

/// `path` as an absolute path: relative paths resolve against the session's working
/// directory. Lexical only.
#[must_use]
pub fn absolute(cwd: &str, path: &str) -> String {
    if path.starts_with('/') || cwd.is_empty() {
        path.to_owned()
    } else {
        Path::new(cwd).join(path).display().to_string()
    }
}

/// The files a call touches.
#[must_use]
pub fn tool_locations(tool: &str, input: &Value, cwd: &str) -> Vec<Value> {
    let keys: &[&str] = match tool {
        "file_read" | "file_write" | "file_edit" | "file_delete" | "upload" | "download" => {
            &["path"]
        }
        "file_move" => &["from", "to"],
        "list_dir" | "grep" => &["path"],
        _ => &[],
    };
    keys.iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|p| !p.is_empty())
        .map(|p| json!({"path": absolute(cwd, p)}))
        .collect()
}

/// `s` cut to at most `max` bytes at a character boundary, saying how much is missing.
#[must_use]
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [{} more bytes]", &s[..end], s.len() - end)
}

/// `v` with every string longer than `max` bytes cut ([`clip`]).
#[must_use]
pub fn clip_value(v: &Value, max: usize) -> Value {
    match v {
        Value::String(s) if s.len() > max => Value::String(clip(s, max)),
        Value::Array(a) => Value::Array(a.iter().map(|x| clip_value(x, max)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), clip_value(x, max)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn text_content(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": clip(text, CONTENT_TEXT_MAX)}})
}

/// The change a file tool is about to make, as `diff` content. An edit shows the replaced
/// fragment, not the whole file: the file's bytes are in the sandbox, not here.
#[must_use]
pub fn tool_diffs(tool: &str, input: &Value, cwd: &str) -> Vec<Value> {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let Some(path) = s("path").filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    let path = absolute(cwd, path);
    match tool {
        "file_write" => s("content").map_or_else(Vec::new, |new| {
            vec![json!({
                "type": "diff",
                "path": path,
                "oldText": null,
                "newText": clip(new, DIFF_TEXT_MAX),
            })]
        }),
        "file_edit" => match (s("old_string"), s("new_string")) {
            (Some(old), Some(new)) => vec![json!({
                "type": "diff",
                "path": path,
                "oldText": clip(old, DIFF_TEXT_MAX),
                "newText": clip(new, DIFF_TEXT_MAX),
            })],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// What a finished call shows: the error, a command's output, the change a file tool made,
/// or a one-line summary.
#[must_use]
pub fn finish_content(o: &ToolOutcome, cwd: &str) -> Vec<Value> {
    if o.is_error {
        let e = &o.output["error"];
        let message = e["message"].as_str().unwrap_or("the tool call failed");
        let text = match e["code"].as_str() {
            Some(code) => format!("{code}: {message}"),
            None => message.to_owned(),
        };
        return vec![text_content(&text)];
    }
    match o.name.as_str() {
        "bash" | "process_poll" => {
            let out = o.output["stdout"].as_str().unwrap_or("").trim_end();
            let err = o.output["stderr"].as_str().unwrap_or("").trim_end();
            let mut text = [out, err]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let status = summarize_result(&o.name, &o.output, false);
            if o.name == "bash" && status != "exit 0" {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[{status}]"));
            }
            if text.is_empty() {
                Vec::new()
            } else {
                vec![text_content(&text)]
            }
        }
        "file_write" | "file_edit" => tool_diffs(&o.name, &o.input, cwd),
        name if mcp_parts(name).is_some() => o.output["content"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map_or_else(Vec::new, |t| vec![text_content(t)]),
        name => vec![text_content(&summarize_result(name, &o.output, false))],
    }
}

fn tool_meta(tool: &str, names: &McpNames) -> Value {
    let mut m = json!({"toolName": tool});
    if let Some((server, name)) = names.parts(tool) {
        m["mcpServer"] = json!(server);
        m["mcpTool"] = json!(name);
    }
    json!({"sandcrab": m})
}

/// The fields that describe a call before it ran: for the `tool_call` update and for the
/// `toolCall` of a permission request. An MCP tool is titled and marked (`_meta`) with its
/// real names, as `names` knows them.
#[must_use]
pub fn tool_call_fields(
    id: &str,
    tool: &str,
    input: &Value,
    cwd: &str,
    names: &McpNames,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("toolCallId".into(), json!(id));
    let title = match names.parts(tool) {
        Some((server, name)) => format!("{server}: {name}"),
        None => tool_title(tool, input),
    };
    m.insert("title".into(), json!(title));
    m.insert("kind".into(), json!(tool_kind(tool)));
    let locations = tool_locations(tool, input, cwd);
    if !locations.is_empty() {
        m.insert("locations".into(), Value::Array(locations));
    }
    let diffs = tool_diffs(tool, input, cwd);
    if !diffs.is_empty() {
        m.insert("content".into(), Value::Array(diffs));
    }
    m.insert("rawInput".into(), clip_value(input, RAW_INPUT_STRING_MAX));
    m.insert("_meta".into(), tool_meta(tool, names));
    m
}

fn finish_fields(o: &ToolOutcome, cwd: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("toolCallId".into(), json!(o.id));
    m.insert(
        "status".into(),
        json!(if o.is_error { "failed" } else { "completed" }),
    );
    // A call's content is replaced, not added to: an empty list would drop the diff.
    let content = finish_content(o, cwd);
    if !content.is_empty() {
        m.insert("content".into(), Value::Array(content));
    }
    m.insert(
        "rawOutput".into(),
        clip_value(&o.output, RAW_OUTPUT_STRING_MAX),
    );
    m
}

fn update(kind: &str, mut fields: Map<String, Value>) -> Value {
    fields.insert("sessionUpdate".into(), json!(kind));
    Value::Object(fields)
}

/// `tool_call_update` that only moves a call to `status`.
#[must_use]
pub fn tool_status(id: &str, status: &str) -> Value {
    json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status})
}

fn chunk(kind: &str, text: &str, message_id: &str) -> Value {
    json!({
        "sessionUpdate": kind,
        "content": {"type": "text", "text": text},
        "messageId": message_id,
    })
}

/// Token usage as ACP spells it. `inputTokens` are the uncached prompt tokens; cache reads
/// and writes are counted apart, and `totalTokens` is everything.
#[must_use]
pub fn usage_json(u: &Usage) -> Value {
    json!({
        "inputTokens": u.input_tokens,
        "outputTokens": u.output_tokens,
        "cachedReadTokens": u.cache_read_input_tokens,
        "cachedWriteTokens": u.cache_creation_input_tokens,
        "totalTokens": u.prompt_tokens() + u.output_tokens,
    })
}

/// The answer to `session/prompt` for a turn that ended with `outcome`. `failure` is the
/// class of the model failure that ended it, when one did: a sign-in problem is ACP's
/// "authentication required", decided from the provider's status and error type and never
/// from words in the message (a tool result that quotes `HTTP 401` is not a sign-in problem).
pub fn prompt_result(
    outcome: &TurnOutcome,
    usage: &Usage,
    failure: Option<ErrorClass>,
) -> Result<Value, RpcError> {
    // A turn the harness stopped at one of its own limits: ACP has one stop reason for
    // that, `max_turn_requests`; which limit it was is in `_meta.sandcrab.stop`.
    let mut meta = None;
    let stop = match outcome {
        TurnOutcome::Done => "end_turn",
        TurnOutcome::MaxTurns => "max_turn_requests",
        TurnOutcome::BudgetExceeded(m) => {
            meta = Some(json!({
                "kind": "budget_exceeded",
                "limit": crate::engine::budget::limit_of(m),
                "message": m,
            }));
            "max_turn_requests"
        }
        TurnOutcome::LoopDetected(m) => {
            meta = Some(json!({"kind": "loop_detected", "message": m}));
            "max_turn_requests"
        }
        // The conversation is kept and the session goes on, but this prompt was not
        // answered: an error the client shows, with a kind it can act on (offer a new
        // session, or a smaller request).
        TurnOutcome::ContextFull(m) => {
            return Err(RpcError::new(INTERNAL_ERROR, m.clone())
                .with_data(json!({"kind": "context_limit"})));
        }
        TurnOutcome::Refused => "refusal",
        TurnOutcome::Interrupted => "cancelled",
        TurnOutcome::SandboxLost(m) => {
            return Err(RpcError::internal(format!("the sandbox is gone: {m}"))
                .with_data(json!({"kind": "sandbox_lost"})));
        }
        TurnOutcome::Failed(m) => {
            let code = match failure {
                Some(ErrorClass::Auth) => AUTH_REQUIRED,
                _ => INTERNAL_ERROR,
            };
            let mut data = json!({"kind": "model_error"});
            if let Some(class) = failure {
                data["class"] = json!(class);
            }
            return Err(RpcError::new(code, m.clone()).with_data(data));
        }
    };
    let mut result = json!({"stopReason": stop, "usage": usage_json(usage)});
    if let Some(stop) = meta {
        result["_meta"] = json!({"sandcrab": {"stop": stop}});
    }
    Ok(result)
}

/// The text of a `session/prompt`: text blocks, embedded text resources and resource links.
/// Images, audio and binary resources are refused (the capabilities do not offer them).
pub fn prompt_text(prompt: &Value) -> Result<String, RpcError> {
    let Some(blocks) = prompt.as_array() else {
        return Err(RpcError::invalid_params(
            "`prompt` must be a list of content blocks",
        ));
    };
    let mut parts: Vec<String> = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => parts.push(b["text"].as_str().unwrap_or("").to_owned()),
            Some("resource_link") => {
                let uri = b["uri"].as_str().unwrap_or("");
                let name = b["name"].as_str().unwrap_or(uri);
                parts.push(format!("[{name}]({uri})"));
            }
            Some("resource") => {
                let r = &b["resource"];
                let Some(text) = r["text"].as_str() else {
                    return Err(RpcError::invalid_params(
                        "embedded binary resources are not supported",
                    ));
                };
                let uri = r["uri"].as_str().unwrap_or("");
                parts.push(format!("<resource uri=\"{uri}\">\n{text}\n</resource>"));
            }
            Some(other) => {
                return Err(RpcError::invalid_params(format!(
                    "`{other}` content is not supported in a prompt"
                )));
            }
            None => {
                return Err(RpcError::invalid_params("a content block needs a `type`"));
            }
        }
    }
    let text = parts.join("\n\n");
    if text.trim().is_empty() {
        return Err(RpcError::invalid_params("the prompt is empty"));
    }
    Ok(text)
}

/// `modes` of a session answer.
#[must_use]
pub fn mode_state(mode: Mode) -> Value {
    json!({
        "currentModeId": mode.id(),
        "availableModes": Mode::ALL
            .iter()
            .map(|m| json!({"id": m.id(), "name": m.name(), "description": m.description()}))
            .collect::<Vec<_>>(),
    })
}

/// `configOptions` of a session answer: the mode and the model. The current model is always
/// listed, also when it is not one of `models`.
#[must_use]
pub fn config_options(mode: Mode, model: &str, models: &[String]) -> Value {
    let mut listed: Vec<&str> = models.iter().map(String::as_str).collect();
    if !listed.contains(&model) {
        listed.insert(0, model);
    }
    json!([
        {
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": mode.id(),
            "options": Mode::ALL
                .iter()
                .map(|m| json!({"value": m.id(), "name": m.name(), "description": m.description()}))
                .collect::<Vec<_>>(),
        },
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": model,
            "options": listed.iter().map(|m| json!({"value": m, "name": m})).collect::<Vec<_>>(),
        },
    ])
}

/// A model id this side is willing to send to a provider: a short token, no spaces.
#[must_use]
pub fn valid_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/@[]-".contains(c))
}

/// How the engine's manual compaction says it was cancelled ([`EventKind::Error`]).
pub const COMPACT_CANCELLED: &str = "compaction cancelled";
/// How the engine's manual compaction says the conversation is too short to compact.
pub const COMPACT_NOTHING: &str = "nothing to compact";
/// How the engine's automatic path says a compaction failed and the turn goes on.
pub const COMPACT_AUTO_FAILED: &str = "the conversation could not be compacted";

/// Errors the engine may report while a manual compaction runs that do not end it: the
/// journal could not be written (before `Compacted`, or queued since the session started),
/// or an idle sandbox could not be stopped. Ending the `/compact` on one of these would
/// answer it early and report the real end as a second compaction.
const NOT_A_COMPACTION_END: [&str; 3] = [
    "this session is no longer saved",
    "the session's events are not saved",
    "stopping the idle sandbox",
];

/// How the engine's answer to `Op::Compact` ended a manual compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactEnd {
    Compacted,
    Cancelled,
    /// Too short to compact.
    Nothing,
    /// Any other error: the compaction failed (model, budget, refused).
    Failed,
}

/// Whether `kind` ends a manual compaction, and how. The engine answers `Op::Compact` with
/// exactly one `Compacted` or `Error`; errors it reports along the way are not the answer.
#[must_use]
pub fn compact_end(kind: &EventKind) -> Option<CompactEnd> {
    match kind {
        EventKind::Compacted { .. } => Some(CompactEnd::Compacted),
        EventKind::Error { message } => Some(compact_error_end(message)?),
        _ => None,
    }
}

fn compact_error_end(message: &str) -> Option<CompactEnd> {
    if NOT_A_COMPACTION_END.iter().any(|p| message.starts_with(p)) {
        None
    } else if message.starts_with(COMPACT_CANCELLED) {
        Some(CompactEnd::Cancelled)
    } else if message.starts_with(COMPACT_NOTHING) {
        Some(CompactEnd::Nothing)
    } else {
        Some(CompactEnd::Failed)
    }
}

/// Compactions reported as ACP `compaction_update`s: the client advertised
/// `clientCapabilities.session.compaction` and the agent owns compaction
/// (`docs/design/host-mode.md` §5.7). Shared by a session's [`Mapper`] and whoever starts
/// a manual compaction ([`CompactionUpdates::start`]): the engine reports a compaction
/// only when it has ended.
#[derive(Debug, Clone, Default)]
pub struct CompactionUpdates {
    /// The manual compaction announced `in_progress` and not ended yet.
    open: Arc<Mutex<Option<(String, CompactReason)>>>,
}

impl CompactionUpdates {
    /// A manual compaction starts: its `in_progress` update. The next compaction the
    /// engine reports, or the next error, ends it.
    pub fn start(&self) -> Value {
        let id = compaction_id();
        let u = compaction_update(&id, "in_progress", CompactReason::Manual, None, None);
        *self.open.lock().expect("lock") = Some((id, CompactReason::Manual));
        u
    }

    fn take(&self) -> Option<(String, CompactReason)> {
        self.open.lock().expect("lock").take()
    }
}

/// Whether a prompt's text is the `/compact` command (`docs/design/host-mode.md` §5.7
/// point 5): the word alone, or followed by whitespace and anything (ignored).
#[must_use]
pub fn is_compact_command(text: &str) -> bool {
    match text.trim().strip_prefix("/compact") {
        Some(rest) => rest.is_empty() || rest.starts_with(char::is_whitespace),
        None => false,
    }
}

/// The one short `agent_message_chunk` that tells a `/compact` that did nothing why.
#[must_use]
pub fn compact_note(message: &str) -> Value {
    chunk(
        "agent_message_chunk",
        message,
        &format!("cmd_{}", uuid::Uuid::new_v4().simple()),
    )
}

/// The `available_commands_update` of §5.7 point 6.
#[must_use]
pub fn available_commands() -> Value {
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": [{
            "name": "compact",
            "description": "Compact the conversation to free context window",
        }],
    })
}

/// A new `compactionId`: unique within the session, also across processes that resume it.
fn compaction_id() -> String {
    format!("cmp_{}", uuid::Uuid::new_v4().simple())
}

/// One `compaction_update`. `_meta` replaces the stored value (ACP patch semantics), so
/// every update carries the whole `_meta.sandcrab` of its state.
fn compaction_update(
    id: &str,
    status: &str,
    reason: CompactReason,
    numbers: Option<Value>,
    error: Option<&str>,
) -> Value {
    let mut meta = json!({"reason": reason.as_str()});
    if let Some(Value::Object(n)) = numbers {
        meta.as_object_mut().expect("object").extend(n);
    }
    let mut u = json!({
        "sessionUpdate": "compaction_update",
        "compactionId": id,
        "status": status,
        "_meta": {"sandcrab": meta},
    });
    if let Some(e) = error {
        u["error"] = json!(e);
    }
    u
}

/// Turns the events of one session into `session/update` payloads.
#[derive(Debug)]
pub struct Mapper {
    cwd: String,
    /// Calls that were announced with a `tool_call` and have not finished.
    open: HashSet<String>,
    turn: u64,
    block: u64,
    /// Usage of the whole session, earlier runs of a resumed one included.
    session: UsageTotals,
    /// Usage since this process started.
    run: UsageTotals,
    names: McpNames,
    /// Set: compactions are `compaction_update`s; unset: the `usage_update` of 0.4.
    compactions: Option<CompactionUpdates>,
}

impl Mapper {
    /// `prior`: the usage of a resumed session so far.
    #[must_use]
    pub fn new(cwd: impl Into<String>, prior: UsageTotals) -> Self {
        Self {
            cwd: cwd.into(),
            open: HashSet::new(),
            turn: 0,
            block: 0,
            session: prior,
            run: UsageTotals::default(),
            names: McpNames::default(),
            compactions: None,
        }
    }

    /// Report compactions as ACP `compaction_update`s ([`CompactionUpdates`]).
    #[must_use]
    pub fn with_compaction_updates(mut self, c: CompactionUpdates) -> Self {
        self.compactions = Some(c);
        self
    }

    /// A compaction ended: with `compaction_update`s, `in_progress` unless it was announced,
    /// the meter at the count after, then `completed`.
    fn compacted(
        c: &CompactionUpdates,
        reason: CompactReason,
        method: crate::engine::CompactMethod,
        tokens_before: u64,
        tokens_after: u64,
        window: u64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        let id = match c.take() {
            Some((id, _)) => id,
            None => {
                let id = compaction_id();
                out.push(compaction_update(&id, "in_progress", reason, None, None));
                id
            }
        };
        out.push(json!({
            "sessionUpdate": "usage_update",
            "used": tokens_after,
            "size": window,
        }));
        out.push(compaction_update(
            &id,
            "completed",
            reason,
            Some(json!({
                "method": method.as_str(),
                "tokensBefore": tokens_before,
                "tokensAfter": tokens_after,
            })),
            None,
        ));
        out
    }

    /// An error of the engine that ends a compaction: the announced manual one, or a failed
    /// automatic one (announced and ended at once). Other errors say nothing here.
    fn compaction_error(c: &CompactionUpdates, message: &str) -> Vec<Value> {
        let end = compact_error_end(message);
        if let Some((id, reason)) = end.and_then(|_| c.take()) {
            let (status, numbers) = match end {
                Some(CompactEnd::Cancelled) => ("cancelled", None),
                Some(CompactEnd::Nothing) => ("failed", Some(json!({"nothingToCompact": true}))),
                _ => ("failed", None),
            };
            return vec![compaction_update(
                &id,
                status,
                reason,
                numbers,
                Some(message),
            )];
        }
        if message.starts_with(COMPACT_AUTO_FAILED) {
            let id = compaction_id();
            return vec![
                compaction_update(&id, "in_progress", CompactReason::Auto, None, None),
                compaction_update(&id, "failed", CompactReason::Auto, None, Some(message)),
            ];
        }
        Vec::new()
    }

    /// The real names of the session's MCP tools, for titles and `_meta`.
    #[must_use]
    pub fn with_mcp_names(mut self, names: McpNames) -> Self {
        self.names = names;
        self
    }

    /// The turn is over: calls that were announced and never finished (their turn was
    /// cancelled under them) are closed as failed, so every call a client saw start ends.
    pub fn close_open(&mut self) -> Vec<Value> {
        let mut left: Vec<String> = self.open.drain().collect();
        left.sort();
        left.iter().map(|id| tool_status(id, "failed")).collect()
    }

    fn message_id(&self) -> String {
        format!("t{}-b{}", self.turn, self.block)
    }

    /// The updates one event means, in order. `asks` says whether a call of a tool waits
    /// for permission before it runs (then it is announced `pending`, else `in_progress`).
    pub fn updates(&mut self, kind: &EventKind, asks: &dyn Fn(&str) -> bool) -> Vec<Value> {
        match kind {
            EventKind::TurnStarted { turn } => {
                self.turn = *turn;
                self.block = 0;
                Vec::new()
            }
            EventKind::BlockStarted { .. } => {
                self.block += 1;
                Vec::new()
            }
            EventKind::TextDelta { text } if !text.is_empty() => {
                vec![chunk("agent_message_chunk", text, &self.message_id())]
            }
            EventKind::ThinkingDelta { text } if !text.is_empty() => {
                vec![chunk("agent_thought_chunk", text, &self.message_id())]
            }
            EventKind::ToolCallStarted { id, name, input } => {
                self.open.insert(id.clone());
                let mut f = tool_call_fields(id, name, input, &self.cwd, &self.names);
                let status = if asks(name) { "pending" } else { "in_progress" };
                f.insert("status".into(), json!(status));
                vec![update("tool_call", f)]
            }
            EventKind::ToolCallFinished { outcome, .. } => {
                let finish = finish_fields(outcome, &self.cwd);
                if self.open.remove(&outcome.id) {
                    return vec![update("tool_call_update", finish)];
                }
                // A call that was answered without being run (cut off by max_tokens, bad
                // input, a refusal) was never announced: announce it with its end.
                let mut f = tool_call_fields(
                    &outcome.id,
                    &outcome.name,
                    &outcome.input,
                    &self.cwd,
                    &self.names,
                );
                f.extend(finish);
                vec![update("tool_call", f)]
            }
            EventKind::Compacted {
                reason,
                method,
                tokens_before,
                tokens_after,
                window,
                ..
            } if self.compactions.is_some() => Self::compacted(
                self.compactions.as_ref().expect("checked"),
                *reason,
                *method,
                *tokens_before,
                *tokens_after,
                *window,
            ),
            EventKind::Error { message } => match &self.compactions {
                Some(c) => Self::compaction_error(c, message),
                None => Vec::new(),
            },
            // The context meter moves down: the same update as for usage, with what
            // happened in `_meta` for a client that wants to say so.
            EventKind::Compacted {
                reason,
                method,
                messages_before,
                messages_after,
                tokens_before,
                tokens_after,
                window,
            } => {
                vec![json!({
                    "sessionUpdate": "usage_update",
                    "used": tokens_after,
                    "size": window,
                    "_meta": {"sandcrab": {"compaction": {
                        "reason": reason.as_str(),
                        "method": method.as_str(),
                        "messagesBefore": messages_before,
                        "messagesAfter": messages_after,
                        "tokensBefore": tokens_before,
                        "tokensAfter": tokens_after,
                    }}},
                })]
            }
            EventKind::Usage {
                model,
                usage,
                context,
                ..
            } => {
                self.session.add(model, usage);
                self.run.add(model, usage);
                // `used` is what the conversation takes of the window now (the provider's
                // count for this request and its answer), `size` the window the engine
                // works with: never 0, so a client's context meter always has a scale.
                let mut u = json!({
                    "sessionUpdate": "usage_update",
                    "used": context.used,
                    "size": context.window,
                });
                let (session_usd, priced) = self.session.cost();
                let mut meta = json!({
                    "model": model,
                    "costKnown": priced,
                    "usage": usage_json(usage),
                });
                if priced {
                    u["cost"] = json!({"amount": session_usd, "currency": "USD"});
                    meta["runCostUsd"] = json!(self.run.cost().0);
                }
                u["_meta"] = json!({"sandcrab": meta});
                vec![u]
            }
            _ => Vec::new(),
        }
    }
}

/// The text blocks of a stored message's content (a string, or a list of blocks).
fn text_blocks(content: &Value) -> Vec<&str> {
    match content {
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// A stored conversation as the updates that would have reported it (`session/load`).
/// Text the harness put in front of a prompt (project instructions, the resume note) is
/// left out: `skip` says which text blocks are not the user's.
#[must_use]
pub fn replay(
    messages: &[Value],
    cwd: &str,
    names: &McpNames,
    skip: &dyn Fn(&str) -> bool,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut calls: HashMap<String, (String, Value)> = HashMap::new();
    for (n, msg) in messages.iter().enumerate() {
        let id = format!("h{n}");
        let content = &msg["content"];
        if msg["role"] == "assistant" {
            for b in content.as_array().map(Vec::as_slice).unwrap_or_default() {
                match b["type"].as_str() {
                    Some("text") => {
                        let t = b["text"].as_str().unwrap_or("");
                        if !t.is_empty() {
                            out.push(chunk("agent_message_chunk", t, &id));
                        }
                    }
                    Some("thinking") => {
                        let t = b["thinking"].as_str().unwrap_or("");
                        if !t.is_empty() {
                            out.push(chunk("agent_thought_chunk", t, &id));
                        }
                    }
                    Some("tool_use") => {
                        let call = b["id"].as_str().unwrap_or("").to_owned();
                        let name = b["name"].as_str().unwrap_or("").to_owned();
                        let (name, input) = crate::catalog::unwrap_tool_call(&name, &b["input"]);
                        let mut f = tool_call_fields(&call, &name, &input, cwd, names);
                        f.insert("status".into(), json!("pending"));
                        out.push(update("tool_call", f));
                        calls.insert(call, (name, input));
                    }
                    _ => {}
                }
            }
            continue;
        }
        for t in text_blocks(content) {
            if !t.is_empty() && !skip(t) {
                out.push(chunk("user_message_chunk", t, &id));
            }
        }
        for b in content.as_array().map(Vec::as_slice).unwrap_or_default() {
            if b["type"] != "tool_result" {
                continue;
            }
            let call = b["tool_use_id"].as_str().unwrap_or("");
            let Some((name, input)) = calls.remove(call) else {
                continue;
            };
            // The result is the tool's JSON as a string, or `[text, image]` blocks.
            let raw = match &b["content"] {
                Value::String(s) => s.as_str(),
                other => other[0]["text"].as_str().unwrap_or(""),
            };
            let output = serde_json::from_str(raw).unwrap_or_else(|_| json!(raw));
            let o = ToolOutcome {
                id: call.to_owned(),
                name,
                input,
                output,
                is_error: b["is_error"] == true,
                fatal: false,
                elapsed: std::time::Duration::ZERO,
                image: None,
            };
            out.push(update("tool_call_update", finish_fields(&o, cwd)));
        }
    }
    // A call the conversation never answered (it was cut off) is closed as failed.
    let mut left: Vec<String> = calls.into_keys().collect();
    left.sort();
    out.extend(left.iter().map(|id| tool_status(id, "failed")));
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::engine::TurnTimings;

    fn never(_: &str) -> bool {
        false
    }

    fn started(id: &str, name: &str, input: Value) -> EventKind {
        EventKind::ToolCallStarted {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    fn finished(id: &str, name: &str, input: Value, output: Value, is_error: bool) -> EventKind {
        EventKind::ToolCallFinished {
            outcome: Arc::new(ToolOutcome {
                id: id.into(),
                name: name.into(),
                input,
                output,
                is_error,
                fatal: false,
                elapsed: Duration::ZERO,
                image: None,
            }),
            timing: None,
        }
    }

    #[test]
    fn only_tools_that_change_something_ask_and_only_in_ask_mode() {
        for t in [
            "bash",
            "file_write",
            "file_edit",
            "file_delete",
            "file_move",
            "process_start",
            "process_stdin",
            "process_kill",
            "upload",
            "mcp__app__send",
            "a_tool_added_later",
        ] {
            assert!(asks_permission(Mode::Ask, t), "{t}");
            assert!(!asks_permission(Mode::Auto, t), "{t}");
        }
        for t in READ_ONLY_TOOLS {
            assert!(!asks_permission(Mode::Ask, t), "{t}");
        }
        // Every sandbox tool is either read-only or asks: none is forgotten.
        for t in sandcrab_sdk::TOOL_NAMES {
            assert_ne!(tool_kind(t), "other", "{t} has no kind");
        }
        assert_eq!(Mode::parse("ask"), Some(Mode::Ask));
        assert_eq!(Mode::parse("auto"), Some(Mode::Auto));
        assert_eq!(Mode::parse("bypass"), None);
    }

    #[test]
    fn text_and_thoughts_are_chunks_with_a_message_id_per_block() {
        let mut m = Mapper::new("/w", UsageTotals::default());
        assert!(
            m.updates(&EventKind::TurnStarted { turn: 3 }, &never)
                .is_empty()
        );
        m.updates(
            &EventKind::BlockStarted {
                kind: "thinking".into(),
            },
            &never,
        );
        let u = m.updates(&EventKind::ThinkingDelta { text: "hm".into() }, &never);
        assert_eq!(
            u,
            [json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "hm"},
                "messageId": "t3-b1",
            })]
        );
        m.updates(
            &EventKind::BlockStarted {
                kind: "text".into(),
            },
            &never,
        );
        let a = m.updates(&EventKind::TextDelta { text: "Hel".into() }, &never);
        let b = m.updates(&EventKind::TextDelta { text: "lo".into() }, &never);
        assert_eq!(a[0]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(a[0]["messageId"], "t3-b2");
        assert_eq!(b[0]["messageId"], "t3-b2");
        assert_eq!(b[0]["content"]["text"], "lo");
        assert!(
            m.updates(
                &EventKind::TextDelta {
                    text: String::new()
                },
                &never
            )
            .is_empty()
        );
    }

    #[test]
    fn a_command_is_announced_and_ends_with_its_output() {
        let mut m = Mapper::new("/w", UsageTotals::default());
        let input = json!({"command": "npm test\necho done"});
        let u = m.updates(&started("t1", "bash", input.clone()), &|t| t == "bash");
        assert_eq!(
            u,
            [json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "t1",
                "title": "npm test…",
                "kind": "execute",
                "status": "pending",
                "rawInput": input,
                "_meta": {"sandcrab": {"toolName": "bash"}},
            })]
        );
        let out = json!({"exit_code": 2, "stdout": "a\n", "stderr": "boom\n"});
        let u = m.updates(
            &finished("t1", "bash", input.clone(), out.clone(), false),
            &never,
        );
        assert_eq!(
            u,
            [json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "a\nboom\n[exit 2]"}}],
                "rawOutput": out,
            })]
        );
        // A quiet, successful command has no content at all.
        m.updates(&started("t2", "bash", input.clone()), &never);
        let quiet = json!({"exit_code": 0, "stdout": "", "stderr": ""});
        let u = m.updates(&finished("t2", "bash", input, quiet, false), &never);
        assert!(u[0].get("content").is_none());
        assert_eq!(u[0]["status"], "completed");
    }

    #[test]
    fn file_tools_carry_kind_locations_and_diffs() {
        let mut m = Mapper::new("/work/app", UsageTotals::default());
        let edit = json!({"path": "src/a.rs", "old_string": "x = 1", "new_string": "x = 2"});
        let u = m.updates(&started("e1", "file_edit", edit.clone()), &never);
        assert_eq!(u[0]["kind"], "edit");
        assert_eq!(u[0]["status"], "in_progress");
        assert_eq!(u[0]["title"], "Edit src/a.rs");
        assert_eq!(u[0]["locations"], json!([{"path": "/work/app/src/a.rs"}]));
        let diff = json!([{
            "type": "diff", "path": "/work/app/src/a.rs", "oldText": "x = 1", "newText": "x = 2",
        }]);
        assert_eq!(u[0]["content"], diff);
        // The end keeps the diff (content is replaced, not appended).
        let done = json!({"replacements": 1, "diff": "@@ -1 +1 @@"});
        let u = m.updates(
            &finished("e1", "file_edit", edit.clone(), done, false),
            &never,
        );
        assert_eq!(u[0]["content"], diff);
        // A failed edit shows the error instead.
        m.updates(&started("e2", "file_edit", edit.clone()), &never);
        let err = json!({"error": {"code": "not_found", "message": "no match"}});
        let u = m.updates(&finished("e2", "file_edit", edit, err, true), &never);
        assert_eq!(u[0]["status"], "failed");
        assert_eq!(u[0]["content"][0]["content"]["text"], "not_found: no match");

        let write = json!({"path": "/abs/new.txt", "content": "hi\n"});
        let u = m.updates(&started("w1", "file_write", write), &never);
        assert_eq!(u[0]["title"], "Write /abs/new.txt");
        assert_eq!(
            u[0]["content"],
            json!([{"type": "diff", "path": "/abs/new.txt", "oldText": null, "newText": "hi\n"}])
        );

        let mv = json!({"from": "a", "to": "/x/b"});
        let u = m.updates(&started("m1", "file_move", mv), &never);
        assert_eq!(u[0]["kind"], "move");
        assert_eq!(
            u[0]["locations"],
            json!([{"path": "/work/app/a"}, {"path": "/x/b"}])
        );
        let u = m.updates(&started("d1", "file_delete", json!({"path": "a"})), &never);
        assert_eq!(u[0]["kind"], "delete");
        let u = m.updates(&started("g1", "grep", json!({"pattern": "TODO"})), &never);
        assert_eq!(
            (&u[0]["kind"], &u[0]["title"]),
            (&json!("search"), &json!("Search /TODO/"))
        );
        assert!(u[0].get("locations").is_none());
        let u = m.updates(
            &finished("g1", "grep", json!({}), json!({"matches": [1, 2]}), false),
            &never,
        );
        assert_eq!(u[0]["content"][0]["content"]["text"], "2 matches");
    }

    #[test]
    fn mcp_calls_name_their_server_and_tool() {
        let mut m = Mapper::new("/w", UsageTotals::default());
        let u = m.updates(
            &started("c1", "mcp__app__send_message", json!({"to": "x"})),
            &never,
        );
        assert_eq!(u[0]["kind"], "other");
        assert_eq!(u[0]["title"], "app: send_message");
        assert_eq!(
            u[0]["_meta"]["sandcrab"],
            json!({"toolName": "mcp__app__send_message", "mcpServer": "app", "mcpTool": "send_message"})
        );
        let u = m.updates(
            &finished(
                "c1",
                "mcp__app__send_message",
                json!({}),
                json!({"content": "sent"}),
                false,
            ),
            &never,
        );
        assert_eq!(u[0]["content"][0]["content"]["text"], "sent");
    }

    /// A host recognises its own tool by the names it gave, not by the model's.
    #[test]
    fn mcp_calls_carry_the_real_names_of_server_and_tool() {
        let names = McpNames::new(HashMap::from([(
            "mcp__my_app__send_message_0a1b2c3d".to_owned(),
            ("my app".to_owned(), "send.message".to_owned()),
        )]));
        let mut m = Mapper::new("/w", UsageTotals::default()).with_mcp_names(names.clone());
        let u = m.updates(
            &started(
                "c1",
                "mcp__my_app__send_message_0a1b2c3d",
                json!({"to": "x"}),
            ),
            &never,
        );
        assert_eq!(u[0]["title"], "my app: send.message");
        assert_eq!(
            u[0]["_meta"]["sandcrab"],
            json!({
                "toolName": "mcp__my_app__send_message_0a1b2c3d",
                "mcpServer": "my app",
                "mcpTool": "send.message",
            })
        );
        // The same fields in a permission request and in a replayed conversation.
        let f = tool_call_fields(
            "c1",
            "mcp__my_app__send_message_0a1b2c3d",
            &json!({}),
            "/w",
            &names,
        );
        assert_eq!(f["_meta"], u[0]["_meta"]);
        // A tool the session does not have (a stored call): the parts of its name.
        let f = tool_call_fields("c2", "mcp__gone__tool", &json!({}), "/w", &names);
        assert_eq!(f["_meta"]["sandcrab"]["mcpServer"], "gone");
        assert_eq!(f["title"], "gone: tool");
        // Not an MCP tool: no MCP fields.
        let f = tool_call_fields("c3", "bash", &json!({"command": "ls"}), "/w", &names);
        assert_eq!(f["_meta"], json!({"sandcrab": {"toolName": "bash"}}));
    }

    #[test]
    fn a_call_that_never_ran_is_announced_with_its_end() {
        let mut m = Mapper::new("/w", UsageTotals::default());
        let err = json!({"error": {"code": "max_tokens", "message": "cut off"}});
        let u = m.updates(
            &finished("t9", "bash", json!({"command": "ls"}), err, true),
            &never,
        );
        assert_eq!(u.len(), 1);
        assert_eq!(u[0]["sessionUpdate"], "tool_call");
        assert_eq!(u[0]["toolCallId"], "t9");
        assert_eq!(u[0]["status"], "failed");
        assert_eq!(u[0]["title"], "ls");
        assert_eq!(u[0]["content"][0]["content"]["text"], "max_tokens: cut off");
        // A call that started and was cut off by a cancel is closed with the turn.
        m.updates(
            &started("t10", "bash", json!({"command": "sleep 9"})),
            &never,
        );
        assert_eq!(m.close_open(), [tool_status("t10", "failed")]);
        assert!(m.close_open().is_empty());
    }

    #[test]
    fn long_values_are_cut() {
        let big = "é".repeat(40_000);
        let c = clip(&big, 101);
        assert!(
            c.starts_with(&"é".repeat(50)) && c.ends_with("more bytes]"),
            "{}",
            c.len()
        );
        let mut m = Mapper::new("/w", UsageTotals::default());
        let u = m.updates(
            &started(
                "w",
                "file_write",
                json!({"path": "a", "content": "x".repeat(200_000)}),
            ),
            &never,
        );
        assert!(u[0]["rawInput"]["content"].as_str().unwrap().len() < RAW_INPUT_STRING_MAX + 64);
        assert!(u[0]["content"][0]["newText"].as_str().unwrap().len() < DIFF_TEXT_MAX + 64);
        let out = json!({"exit_code": 0, "stdout": "y".repeat(100_000), "stderr": ""});
        let u = m.updates(&finished("w", "bash", json!({}), out, false), &never);
        assert!(u[0]["rawOutput"]["stdout"].as_str().unwrap().len() < RAW_OUTPUT_STRING_MAX + 64);
        assert!(
            u[0]["content"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .len()
                < CONTENT_TEXT_MAX + 64
        );
    }

    #[test]
    fn usage_reports_context_and_cost_of_the_session_and_of_this_run() {
        let mut prior = UsageTotals::default();
        let one = Usage {
            input_tokens: 1_000_000,
            ..Usage::default()
        };
        prior.add("claude-sonnet-5-5", &one);
        let mut m = Mapper::new("/w", prior);
        let u = m.updates(
            &EventKind::Usage {
                step: 1,
                model: "claude-sonnet-5-5".into(),
                usage: Usage {
                    input_tokens: 1_000_000,
                    output_tokens: 10,
                    cache_read_input_tokens: 90,
                    cache_creation_input_tokens: 23,
                    ..Usage::default()
                },
                context: ContextUsage {
                    used: 1_000_123,
                    window: 200_000,
                },
            },
            &never,
        );
        assert_eq!(u[0]["sessionUpdate"], "usage_update");
        assert_eq!(u[0]["used"], 1_000_123);
        assert_eq!(u[0]["size"], 200_000);
        assert_eq!(
            u[0]["_meta"]["sandcrab"]["usage"],
            json!({"inputTokens": 1_000_000, "outputTokens": 10, "cachedReadTokens": 90,
                   "cachedWriteTokens": 23, "totalTokens": 1_000_123})
        );
        assert_eq!(u[0]["cost"]["currency"], "USD");
        let session = u[0]["cost"]["amount"].as_f64().unwrap();
        let run = u[0]["_meta"]["sandcrab"]["runCostUsd"].as_f64().unwrap();
        assert!((session - run - 2.0).abs() < 1e-9, "{session} {run}");
        assert!(run > 2.0 && run < 2.01, "{run}");
        // A model without a price: no invented cost.
        let u = m.updates(
            &EventKind::Usage {
                step: 2,
                model: "other-model".into(),
                usage: one,
                context: ContextUsage {
                    used: 1_000_000,
                    window: 128_000,
                },
            },
            &never,
        );
        assert!(u[0].get("cost").is_none());
        // H1: an unknown model has a window too (the default), never 0.
        assert_eq!(
            (&u[0]["used"], &u[0]["size"]),
            (&json!(1_000_000), &json!(128_000))
        );
        assert_eq!(u[0]["_meta"]["sandcrab"]["costKnown"], false);
        // A model no price table knows, whose server says what it charged (OpenRouter's
        // `usage.cost`): that is the cost.
        let mut m = Mapper::new("/w", UsageTotals::default());
        let u = m.updates(
            &EventKind::Usage {
                step: 1,
                model: "openai/gpt-5.4-nano".into(),
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 7,
                    cost_nanousd: Some(41_600),
                    ..Usage::default()
                },
                context: ContextUsage::default(),
            },
            &never,
        );
        // A compaction moves the meter down and says what happened.
        let c = m.updates(
            &EventKind::Compacted {
                reason: crate::engine::CompactReason::Auto,
                method: crate::engine::CompactMethod::Stubbed,
                messages_before: 80,
                messages_after: 7,
                tokens_before: 150_000,
                tokens_after: 21_000,
                window: 200_000,
            },
            &never,
        );
        assert_eq!(c[0]["sessionUpdate"], "usage_update");
        assert_eq!(
            (&c[0]["used"], &c[0]["size"]),
            (&json!(21_000), &json!(200_000))
        );
        assert_eq!(
            c[0]["_meta"]["sandcrab"]["compaction"],
            json!({"reason": "auto", "method": "stubbed", "messagesBefore": 80, "messagesAfter": 7,
                   "tokensBefore": 150_000, "tokensAfter": 21_000})
        );
        assert!(c[0]["_meta"]["sandcrab"].get("usage").is_none());
        let said = u[0]["cost"]["amount"].as_f64().unwrap();
        assert!((said - 0.000_041_6).abs() < 1e-12, "{said}");
        assert_eq!(u[0]["_meta"]["sandcrab"]["costKnown"], true);
    }

    fn compacted(reason: crate::engine::CompactReason) -> EventKind {
        EventKind::Compacted {
            reason,
            method: crate::engine::CompactMethod::Summary,
            messages_before: 80,
            messages_after: 7,
            tokens_before: 150_000,
            tokens_after: 21_000,
            window: 200_000,
        }
    }

    fn error(message: &str) -> EventKind {
        EventKind::Error {
            message: message.into(),
        }
    }

    fn with_updates() -> (Mapper, CompactionUpdates) {
        let c = CompactionUpdates::default();
        (
            Mapper::new("/w", UsageTotals::default()).with_compaction_updates(c.clone()),
            c,
        )
    }

    fn is_id(v: &Value) -> bool {
        v.as_str().is_some_and(|id| {
            id.len() == 36
                && id.starts_with("cmp_")
                && id[4..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    }

    #[test]
    fn an_automatic_compaction_is_announced_metered_then_completed() {
        use crate::engine::CompactReason::{Auto, Overflow};
        for (reason, name) in [(Auto, "auto"), (Overflow, "overflow")] {
            let (mut m, _) = with_updates();
            let u = m.updates(&compacted(reason), &never);
            assert_eq!(u.len(), 3, "{u:?}");
            let id = &u[0]["compactionId"];
            assert!(is_id(id), "{id}");
            assert_eq!(
                u[0],
                json!({"sessionUpdate": "compaction_update", "compactionId": id,
                       "status": "in_progress", "_meta": {"sandcrab": {"reason": name}}})
            );
            // The meter at the count after, with no `_meta`: the numbers are said once.
            assert_eq!(
                u[1],
                json!({"sessionUpdate": "usage_update", "used": 21_000, "size": 200_000})
            );
            assert_eq!(
                u[2],
                json!({"sessionUpdate": "compaction_update", "compactionId": id,
                       "status": "completed", "_meta": {"sandcrab": {"reason": name,
                       "method": "summary", "tokensBefore": 150_000, "tokensAfter": 21_000}}})
            );
            // A second compaction is a new entity.
            let again = m.updates(&compacted(reason), &never);
            assert_ne!(&again[0]["compactionId"], id);
        }
    }

    #[test]
    fn a_manual_compaction_ends_the_entity_it_started() {
        let (mut m, c) = with_updates();
        let started = c.start();
        let id = started["compactionId"].clone();
        assert!(is_id(&id), "{id}");
        assert_eq!(
            started,
            json!({"sessionUpdate": "compaction_update", "compactionId": id,
                   "status": "in_progress", "_meta": {"sandcrab": {"reason": "manual"}}})
        );
        let u = m.updates(&compacted(crate::engine::CompactReason::Manual), &never);
        assert_eq!(u.len(), 2, "{u:?}");
        assert_eq!(u[0]["sessionUpdate"], "usage_update");
        assert_eq!(u[0]["used"], 21_000);
        assert_eq!(
            u[1],
            json!({"sessionUpdate": "compaction_update", "compactionId": id,
                   "status": "completed", "_meta": {"sandcrab": {"reason": "manual",
                   "method": "summary", "tokensBefore": 150_000, "tokensAfter": 21_000}}})
        );
        // Ended: an unrelated error afterwards says nothing.
        assert!(m.updates(&error("tool failed"), &never).is_empty());
    }

    #[test]
    fn a_manual_compaction_that_does_not_compact_fails_or_is_cancelled() {
        let cases = [
            (
                "compaction failed, the conversation is unchanged: the API failed",
                "failed",
                json!({"reason": "manual"}),
            ),
            (
                "nothing to compact: the conversation is too short to summarise",
                "failed",
                json!({"reason": "manual", "nothingToCompact": true}),
            ),
            (
                "compaction cancelled: the conversation is unchanged",
                "cancelled",
                json!({"reason": "manual"}),
            ),
        ];
        for (message, status, meta) in cases {
            let (mut m, c) = with_updates();
            let id = c.start()["compactionId"].clone();
            let u = m.updates(&error(message), &never);
            assert_eq!(
                u,
                vec![
                    json!({"sessionUpdate": "compaction_update", "compactionId": id,
                            "status": status, "error": message, "_meta": {"sandcrab": meta}})
                ]
            );
            // No meter: nothing changed. The entity is ended once.
            assert!(m.updates(&error(message), &never).is_empty());
        }
    }

    #[test]
    fn a_failed_automatic_compaction_is_announced_and_failed() {
        let (mut m, _) = with_updates();
        let message =
            "the conversation could not be compacted (the API failed); going on with all of it";
        let u = m.updates(&error(message), &never);
        assert_eq!(u.len(), 2, "{u:?}");
        let id = &u[0]["compactionId"];
        assert!(is_id(id), "{id}");
        assert_eq!(u[0]["status"], "in_progress");
        assert_eq!(
            u[1],
            json!({"sessionUpdate": "compaction_update", "compactionId": id, "status": "failed",
                   "error": message, "_meta": {"sandcrab": {"reason": "auto"}}})
        );
        // Any other error is not a compaction.
        assert!(
            m.updates(&error("stopped at a limit of this prompt: tokens"), &never)
                .is_empty()
        );
    }

    #[test]
    fn without_the_capability_compactions_are_the_usage_update_of_0_4() {
        let mut m = Mapper::new("/w", UsageTotals::default());
        let u = m.updates(&compacted(crate::engine::CompactReason::Manual), &never);
        assert_eq!(
            u,
            vec![
                json!({"sessionUpdate": "usage_update", "used": 21_000, "size": 200_000,
                        "_meta": {"sandcrab": {"compaction": {"reason": "manual",
                        "method": "summary", "messagesBefore": 80, "messagesAfter": 7,
                        "tokensBefore": 150_000, "tokensAfter": 21_000}}}})
            ]
        );
        for message in [
            "the conversation could not be compacted (x); going on with all of it",
            "nothing to compact: the conversation is too short to summarise",
            "compaction cancelled: the conversation is unchanged",
        ] {
            assert!(m.updates(&error(message), &never).is_empty());
        }
    }

    /// The engine's messages are what tells a compaction's end apart: pin them.
    #[test]
    fn the_engines_compaction_messages_start_as_mapped() {
        let turn = include_str!("../engine/turn.rs");
        for prefix in [COMPACT_CANCELLED, COMPACT_NOTHING, COMPACT_AUTO_FAILED] {
            assert!(turn.contains(&format!("\"{prefix}")), "{prefix}");
        }
        let engine = format!(
            "{turn}{}{}",
            include_str!("../engine/mod.rs"),
            include_str!("../engine/journal.rs")
        );
        for prefix in NOT_A_COMPACTION_END {
            assert!(engine.contains(&format!("\"{prefix}")), "{prefix}");
        }
    }

    /// A journal or sandbox error while `/compact` runs is not its answer: the entity stays
    /// open and the `Compacted` that follows completes it.
    #[test]
    fn an_error_along_the_way_does_not_end_a_manual_compaction() {
        let (mut m, c) = with_updates();
        let id = c.start()["compactionId"].clone();
        for message in NOT_A_COMPACTION_END {
            let e = error(&format!("{message}: disk full"));
            assert!(m.updates(&e, &never).is_empty(), "{message}");
            assert_eq!(compact_end(&e), None, "{message}");
        }
        let u = m.updates(&compacted(crate::engine::CompactReason::Manual), &never);
        assert_eq!(u.len(), 2, "{u:?}");
        assert_eq!(u[1]["compactionId"], id);
        assert_eq!(u[1]["status"], "completed");
        assert_eq!(
            compact_end(&error(
                "compaction failed, the conversation is unchanged: x"
            )),
            Some(CompactEnd::Failed)
        );
    }

    #[test]
    fn outcomes_become_stop_reasons_or_errors() {
        let u = Usage {
            input_tokens: 10,
            output_tokens: 2,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 5,
            cost_nanousd: None,
        };
        let stop = |o: TurnOutcome| prompt_result(&o, &u, None).unwrap()["stopReason"].clone();
        assert_eq!(stop(TurnOutcome::Done), "end_turn");
        assert_eq!(stop(TurnOutcome::MaxTurns), "max_turn_requests");
        assert_eq!(stop(TurnOutcome::Refused), "refusal");
        assert_eq!(stop(TurnOutcome::Interrupted), "cancelled");
        // M7: a turn stopped at a cap or as a loop ends like one stopped at the step
        // limit, and says which it was.
        let r = prompt_result(
            &TurnOutcome::BudgetExceeded("tokens: this prompt has used 9 tokens".into()),
            &u,
            None,
        )
        .unwrap();
        assert_eq!(r["stopReason"], "max_turn_requests");
        assert_eq!(r["_meta"]["sandcrab"]["stop"]["kind"], "budget_exceeded");
        assert_eq!(r["_meta"]["sandcrab"]["stop"]["limit"], "tokens");
        let r = prompt_result(&TurnOutcome::LoopDetected("the same".into()), &u, None).unwrap();
        assert_eq!(r["stopReason"], "max_turn_requests");
        assert_eq!(
            r["_meta"]["sandcrab"]["stop"],
            json!({"kind": "loop_detected", "message": "the same"})
        );
        assert!(
            prompt_result(&TurnOutcome::MaxTurns, &u, None)
                .unwrap()
                .get("_meta")
                .is_none()
        );
        // H1: a conversation that cannot be made to fit is an error with its own kind.
        let e = prompt_result(
            &TurnOutcome::ContextFull("too long".into()),
            &u,
            Some(ErrorClass::ContextTooLong),
        )
        .unwrap_err();
        assert_eq!(e.code, INTERNAL_ERROR);
        assert_eq!(e.data, Some(json!({"kind": "context_limit"})));
        assert_eq!(
            prompt_result(&TurnOutcome::Done, &u, None).unwrap()["usage"],
            json!({
                "inputTokens": 10, "outputTokens": 2, "cachedReadTokens": 5,
                "cachedWriteTokens": 3, "totalTokens": 20,
            })
        );
        let e = prompt_result(&TurnOutcome::SandboxLost("gone".into()), &u, None).unwrap_err();
        assert_eq!(e.code, INTERNAL_ERROR);
        assert!(e.message.contains("gone"));
        // A sign-in problem is the class the provider layer gave the failure, never words
        // in its text: a model error that only quotes `HTTP 401` is an internal error.
        let failed =
            |m: &str, class| prompt_result(&TurnOutcome::Failed(m.into()), &u, class).unwrap_err();
        let e = failed(
            "API error (HTTP 401, authentication_error): bad key",
            Some(ErrorClass::Auth),
        );
        assert_eq!(e.code, AUTH_REQUIRED);
        assert_eq!(
            e.data,
            Some(json!({"kind": "model_error", "class": "auth"}))
        );
        let quoted = "API error (HTTP 400, invalid_request_error): the tool result said \
            `HTTP 401 authentication_error` and that is not valid here";
        let e = failed(quoted, Some(ErrorClass::InvalidRequest));
        assert_eq!(e.code, INTERNAL_ERROR);
        assert_eq!(e.data.unwrap()["class"], "invalid_request");
        let e = failed(
            "API error (HTTP 529, overloaded_error): busy",
            Some(ErrorClass::Transient),
        );
        assert_eq!(e.code, INTERNAL_ERROR);
        assert_eq!(failed("no class", None).code, INTERNAL_ERROR);
        // `TurnTimings` is not part of the answer; the type is here so a new outcome
        // variant fails to compile above rather than slipping through.
        let _ = TurnTimings::default();
    }

    #[test]
    fn prompts_are_text_resources_and_links() {
        let p = json!([
            {"type": "text", "text": "Fix it."},
            {"type": "resource_link", "uri": "file:///w/a.rs", "name": "a.rs"},
            {"type": "resource", "resource": {"uri": "file:///w/b.rs", "text": "fn b() {}"}},
        ]);
        assert_eq!(
            prompt_text(&p).unwrap(),
            "Fix it.\n\n[a.rs](file:///w/a.rs)\n\n<resource uri=\"file:///w/b.rs\">\nfn b() {}\n</resource>"
        );
        for bad in [
            json!("text"),
            json!([]),
            json!([{"type": "text", "text": "  "}]),
            json!([{"type": "image", "data": "", "mimeType": "image/png"}]),
            json!([{"type": "resource", "resource": {"uri": "x", "blob": "AA=="}}]),
            json!([{"text": "no type"}]),
        ] {
            assert_eq!(
                prompt_text(&bad).unwrap_err().code,
                super::super::rpc::INVALID_PARAMS
            );
        }
    }

    #[test]
    fn session_state_lists_modes_and_models() {
        let models = vec!["m1".to_owned(), "m2".to_owned()];
        let s = mode_state(Mode::Ask);
        assert_eq!(s["currentModeId"], "ask");
        assert_eq!(s["availableModes"].as_array().unwrap().len(), 2);
        let c = config_options(Mode::Auto, "m2", &models);
        assert_eq!(c[0]["id"], "mode");
        assert_eq!(c[0]["currentValue"], "auto");
        assert_eq!(c[1]["id"], "model");
        assert_eq!(c[1]["currentValue"], "m2");
        assert_eq!(c[1]["options"].as_array().unwrap().len(), 2);
        // A model that is not on the list is listed once it is the current one.
        let c = config_options(Mode::Ask, "custom", &models);
        assert_eq!(c[1]["options"][0]["value"], "custom");
        assert!(valid_model_id("claude-sonnet-5-5") && valid_model_id("vendor/model:tag@1"));
        assert!(!valid_model_id("") && !valid_model_id("a b") && !valid_model_id(&"x".repeat(200)));
    }

    #[test]
    fn a_stored_conversation_replays_as_updates() {
        let messages = vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": "<project_instructions>…"},
                {"type": "text", "text": "list the files"},
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "ls first", "signature": "s"},
                {"type": "text", "text": "Looking."},
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "t2", "name": "bash", "input": {"command": "pwd"}},
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1",
                 "content": "{\"exit_code\":0,\"stdout\":\"a.txt\\n\",\"stderr\":\"\"}"},
            ]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "One file."}]}),
            json!({"role": "user", "content": "thanks"}),
        ];
        let u = replay(&messages, "/w", &McpNames::default(), &|t| {
            t.starts_with("<project_instructions>")
        });
        let kinds: Vec<&str> = u
            .iter()
            .map(|x| x["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_thought_chunk",
                "agent_message_chunk",
                "tool_call",
                "tool_call",
                "tool_call_update",
                "agent_message_chunk",
                "user_message_chunk",
                "tool_call_update",
            ]
        );
        assert_eq!(u[0]["content"]["text"], "list the files");
        assert_eq!(u[5]["toolCallId"], "t1");
        assert_eq!(u[5]["status"], "completed");
        assert_eq!(u[5]["content"][0]["content"]["text"], "a.txt");
        // The call that was never answered is closed.
        assert_eq!(
            u[8],
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "failed"})
        );
    }
}
