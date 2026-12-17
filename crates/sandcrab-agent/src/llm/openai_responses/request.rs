//! Engine history (Anthropic-shaped blocks) → a Responses API request body.
//!
//! | Engine (Anthropic shape) | Responses API |
//! | --- | --- |
//! | system prompt | `instructions` (or a first `developer` message, see [`Instructions`]) |
//! | tool `{name, description, input_schema}` | `{type: "function", name, description, parameters, strict: false}` |
//! | user text | `{type: "message", role: "user", content: [{type: "input_text"}]}` |
//! | user `image` block | `input_image` part (`data:` URL for base64 sources) |
//! | user `tool_result` block | `{type: "function_call_output", call_id, output}`: a string, or `input_text` / `input_image` parts when the result has images |
//! | assistant `text` block | `{type: "message", role: "assistant", content: [{type: "output_text"}]}` |
//! | assistant `tool_use` block | `{type: "function_call", call_id, name, arguments}`, `arguments` as a JSON string |
//! | assistant `thinking` block with a stored reasoning item | that item (`type`, `summary`, `content`, `encrypted_content`), in its place; dropped with `echo_reasoning` off or without encrypted content |
//! | other assistant blocks (`redacted_thinking`, `fallback`, server tools) | dropped |
//!
//! Items are sent without their server ids: with `store: false` the server keeps nothing an
//! id could refer to.

use serde_json::{Map, Value, json};

/// The key of a `thinking` block under which the reasoning item is stored as it arrived.
pub const REASONING_ITEM_KEY: &str = "responses_item";

/// Where the system prompt goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Instructions {
    /// The `instructions` field (the documented API).
    #[default]
    Field,
    /// A first input message with `role: "developer"` (what the Codex client sends to the
    /// ChatGPT-backed endpoint).
    DeveloperMessage,
}

/// What shapes the body besides the conversation.
#[derive(Debug, Clone, Copy)]
pub struct BodyOptions<'a> {
    pub model: &'a str,
    /// Sent as `max_output_tokens` when set.
    pub max_output_tokens: Option<u32>,
    /// The engine's effort (`low` .. `max`); sent unchanged as `reasoning.effort`.
    pub effort: Option<&'a str>,
    /// Ask for encrypted reasoning (`include`) and send stored reasoning items back.
    pub echo_reasoning: bool,
    /// Ask for reasoning summaries (`reasoning.summary: "auto"`), shown as thinking.
    pub reasoning_summary: bool,
    pub prompt_cache_key: Option<&'a str>,
    pub instructions: Instructions,
}

/// Anthropic tool definitions → `tools` (function calling). Not strict: the tool schemas
/// have optional properties, which strict mode does not allow.
#[must_use]
pub fn tools(defs: &[Value]) -> Vec<Value> {
    defs.iter()
        .map(|d| {
            let mut f = Map::new();
            f.insert("type".into(), "function".into());
            f.insert("name".into(), d["name"].clone());
            if let Some(desc) = d["description"].as_str() {
                f.insert("description".into(), desc.into());
            }
            let schema = match &d["input_schema"] {
                Value::Null => json!({"type": "object", "properties": {}}),
                s => s.clone(),
            };
            f.insert("parameters".into(), schema);
            f.insert("strict".into(), false.into());
            Value::Object(f)
        })
        .collect()
}

fn input_text(t: &str) -> Value {
    json!({"type": "input_text", "text": t})
}

fn input_image(block: &Value) -> Value {
    let src = &block["source"];
    let url = match src["type"].as_str() {
        Some("base64") => match (src["media_type"].as_str(), src["data"].as_str()) {
            (Some(mt), Some(data)) => Some(format!("data:{mt};base64,{data}")),
            _ => None,
        },
        Some("url") => src["url"].as_str().map(str::to_owned),
        _ => None,
    };
    match url {
        Some(url) => json!({"type": "input_image", "image_url": url}),
        None => input_text("[image omitted: unsupported source]"),
    }
}

fn message(role: &str, content: Vec<Value>) -> Value {
    json!({"type": "message", "role": role, "content": content})
}

/// A `tool_result`'s content as a function call output: a string, or parts when it has
/// images.
fn function_output(content: &Value) -> Value {
    match content {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(blocks) => {
            let parts: Vec<Value> = blocks
                .iter()
                .filter_map(|b| match b["type"].as_str() {
                    Some("text") => Some(input_text(b["text"].as_str().unwrap_or_default())),
                    Some("image") => Some(input_image(b)),
                    _ => None,
                })
                .collect();
            if parts.iter().all(|p| p["type"] == "input_text") {
                let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
                Value::String(texts.join("\n"))
            } else {
                Value::Array(parts)
            }
        }
        _ => Value::String(String::new()),
    }
}

fn user_items(content: &Value, out: &mut Vec<Value>) {
    let blocks = match content {
        Value::String(s) => {
            out.push(message("user", vec![input_text(s)]));
            return;
        }
        Value::Array(b) => b,
        _ => return,
    };
    // Outputs first: they answer the calls of the assistant turn just before.
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => parts.push(input_text(b["text"].as_str().unwrap_or_default())),
            Some("image") => parts.push(input_image(b)),
            Some("tool_result") => out.push(json!({
                "type": "function_call_output",
                "call_id": b["tool_use_id"],
                "output": function_output(&b["content"]),
            })),
            _ => {}
        }
    }
    if !parts.is_empty() {
        out.push(message("user", parts));
    }
}

/// The stored reasoning item of a `thinking` block as an input item, when it can be sent:
/// without its server id and status, and only with its encrypted content.
fn reasoning_item(block: &Value) -> Option<Value> {
    let item = block[REASONING_ITEM_KEY].as_object()?;
    item.get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut out = Map::new();
    out.insert("type".into(), "reasoning".into());
    out.insert(
        "summary".into(),
        item.get("summary").cloned().unwrap_or_else(|| json!([])),
    );
    for key in ["content", "encrypted_content"] {
        if let Some(v) = item.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), v.clone());
        }
    }
    Some(Value::Object(out))
}

fn assistant_items(content: &Value, echo_reasoning: bool, out: &mut Vec<Value>) {
    let output_text = |t: &str| json!({"type": "output_text", "text": t});
    let blocks = match content {
        Value::String(s) => {
            if !s.is_empty() {
                out.push(message("assistant", vec![output_text(s)]));
            }
            return;
        }
        Value::Array(b) => b,
        _ => return,
    };
    // In order: a reasoning item must stay directly before the output it led to.
    let first = out.len();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                let t = b["text"].as_str().unwrap_or_default();
                if !t.is_empty() {
                    out.push(message("assistant", vec![output_text(t)]));
                }
            }
            Some("tool_use") => out.push(json!({
                "type": "function_call",
                "call_id": b["id"],
                "name": b["name"],
                "arguments": match &b["input"] {
                    Value::Null => "{}".to_owned(),
                    v => v.to_string(),
                },
            })),
            Some("thinking") if echo_reasoning => out.extend(reasoning_item(b)),
            _ => {}
        }
    }
    // A reasoning item with no output after it (the turn was cut) is refused by the API.
    while out.len() > first && out.last().is_some_and(|i| i["type"] == "reasoning") {
        out.pop();
    }
}

/// Engine history → `input` items.
#[must_use]
pub fn input(history: &[Value], echo_reasoning: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(history.len() + 1);
    for m in history {
        match m["role"].as_str() {
            Some("user") => user_items(&m["content"], &mut out),
            Some("assistant") => assistant_items(&m["content"], echo_reasoning, &mut out),
            _ => {}
        }
    }
    out
}

/// Request fields the ChatGPT plan endpoint refuses with HTTP 400 (`spikes/siwc/RESULTS.md`).
/// [`body`] sends none of them; [`restrict_to_plan`] makes sure.
pub const PLAN_REFUSED_FIELDS: [&str; 12] = [
    "temperature",
    "metadata",
    "truncation",
    "user",
    "previous_response_id",
    "background",
    "conversation",
    "max_tool_calls",
    "prompt_cache_retention",
    "safety_identifier",
    "top_logprobs",
    "top_p",
];

/// Make `body` what the ChatGPT plan endpoint accepts: streaming, `store: false`, none of
/// [`PLAN_REFUSED_FIELDS`], and no `system` role (it refuses system messages: the system
/// prompt goes to `instructions`, and any other system message becomes a developer one).
pub fn restrict_to_plan(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    for f in PLAN_REFUSED_FIELDS {
        obj.remove(f);
    }
    obj.insert("stream".into(), true.into());
    obj.insert("store".into(), false.into());
    if let Some(items) = obj.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if item["role"] == "system" {
                item["role"] = "developer".into();
            }
        }
    }
}

/// The request body. Streaming and stateless (`store: false`): the whole history is sent
/// every time, as on the other clients.
#[must_use]
pub fn body(req: &crate::llm::Request<'_>, o: &BodyOptions<'_>) -> Value {
    let mut items = input(req.messages, o.echo_reasoning);
    let mut b = json!({
        "model": o.model,
        "stream": true,
        "store": false,
    });
    let obj = b.as_object_mut().expect("object literal");
    if !req.system.is_empty() {
        match o.instructions {
            Instructions::Field => {
                obj.insert("instructions".into(), req.system.into());
            }
            Instructions::DeveloperMessage => {
                items.insert(0, message("developer", vec![input_text(req.system)]));
            }
        }
    }
    obj.insert("input".into(), Value::Array(items));
    if !req.tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools(req.tools)));
        obj.insert("tool_choice".into(), "auto".into());
        obj.insert("parallel_tool_calls".into(), true.into());
    }
    let mut reasoning = Map::new();
    if let Some(e) = o.effort {
        reasoning.insert("effort".into(), e.into());
    }
    if o.reasoning_summary {
        reasoning.insert("summary".into(), "auto".into());
    }
    if !reasoning.is_empty() {
        obj.insert("reasoning".into(), Value::Object(reasoning));
    }
    if o.echo_reasoning {
        obj.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if let Some(n) = o.max_output_tokens {
        obj.insert("max_output_tokens".into(), n.into());
    }
    if let Some(k) = o.prompt_cache_key {
        obj.insert("prompt_cache_key".into(), k.into());
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Request;

    #[test]
    fn the_plan_body_has_no_refused_field_and_no_system_role() {
        let mut b = json!({
            "model": "m", "stream": false, "store": true, "instructions": "be brief",
            "temperature": 0.2, "metadata": {"a": "b"}, "truncation": "auto", "user": "u",
            "previous_response_id": "resp_1", "background": false, "conversation": "c",
            "max_tool_calls": 3, "prompt_cache_retention": "24h", "safety_identifier": "s",
            "top_logprobs": 2, "top_p": 0.9,
            "max_output_tokens": 100, "tool_choice": "auto", "parallel_tool_calls": true,
            "reasoning": {"effort": "low"}, "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": "k",
            "input": [
                {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "s"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            ],
        });
        restrict_to_plan(&mut b);
        for f in PLAN_REFUSED_FIELDS {
            assert!(b.get(f).is_none(), "{f} is sent");
        }
        assert_eq!(b["stream"], true);
        assert_eq!(b["store"], false);
        // What the plan accepts stays.
        for f in [
            "instructions",
            "max_output_tokens",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "include",
            "prompt_cache_key",
        ] {
            assert!(b.get(f).is_some(), "{f} is dropped");
        }
        let roles: Vec<&str> = b["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["role"].as_str())
            .collect();
        assert_eq!(roles, ["developer", "user"]);
    }

    fn opts() -> BodyOptions<'static> {
        BodyOptions {
            model: "m",
            max_output_tokens: None,
            effort: None,
            echo_reasoning: true,
            reasoning_summary: true,
            prompt_cache_key: None,
            instructions: Instructions::Field,
        }
    }

    fn reasoning(encrypted: Option<&str>) -> Value {
        let mut item = json!({
            "type": "reasoning",
            "id": "rs_1",
            "status": "completed",
            "summary": [{"type": "summary_text", "text": "I should look."}],
        });
        if let Some(e) = encrypted {
            item["encrypted_content"] = e.into();
        }
        json!({"type": "thinking", "thinking": "I should look.", REASONING_ITEM_KEY: item})
    }

    fn history() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "list the files"}),
            json!({"role": "assistant", "content": [
                reasoning(Some("gAAAA-opaque")),
                {"type": "text", "text": "Looking."},
                {"type": "tool_use", "id": "call_1", "name": "bash", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "call_2", "name": "download", "input": {"path": "a.png"}},
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "a.png\nb.txt"},
                {"type": "tool_result", "tool_use_id": "call_2", "is_error": false, "content": [
                    {"type": "text", "text": "a.png 2x2"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                ]},
                {"type": "text", "text": "and now?"},
            ]}),
        ]
    }

    #[test]
    fn history_becomes_input_items_in_order() {
        let items = input(&history(), true);
        let kinds: Vec<&str> = items.iter().map(|i| i["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            [
                "message",
                "reasoning",
                "message",
                "function_call",
                "function_call",
                "function_call_output",
                "function_call_output",
                "message"
            ]
        );
        assert_eq!(
            items[0],
            json!({"type": "message", "role": "user",
                   "content": [{"type": "input_text", "text": "list the files"}]})
        );
        // The reasoning item goes back whole, minus what only the server's store knows.
        assert_eq!(
            items[1],
            json!({"type": "reasoning",
                   "summary": [{"type": "summary_text", "text": "I should look."}],
                   "encrypted_content": "gAAAA-opaque"})
        );
        assert_eq!(
            items[2],
            json!({"type": "message", "role": "assistant",
                   "content": [{"type": "output_text", "text": "Looking."}]})
        );
        assert_eq!(items[3]["call_id"], "call_1");
        assert_eq!(items[3]["name"], "bash");
        // Arguments travel as a JSON string.
        let args = items[3]["arguments"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(args).unwrap(),
            json!({"command": "ls"})
        );
        assert!(items[3].get("id").is_none());
        assert_eq!(
            items[5],
            json!({"type": "function_call_output", "call_id": "call_1", "output": "a.png\nb.txt"})
        );
        // A result with an image is sent as parts.
        assert_eq!(
            items[6]["output"],
            json!([
                {"type": "input_text", "text": "a.png 2x2"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
            ])
        );
        assert_eq!(
            items[7]["content"],
            json!([{"type": "input_text", "text": "and now?"}])
        );
    }

    #[test]
    fn reasoning_is_echoed_only_with_encrypted_content_and_when_on() {
        let kinds = |items: &[Value]| -> Vec<String> {
            items
                .iter()
                .map(|i| i["type"].as_str().unwrap().to_owned())
                .collect()
        };
        assert!(!kinds(&input(&history(), false)).contains(&"reasoning".to_owned()));
        // Without encrypted content there is nothing a stateless request can refer to.
        let h = [json!({"role": "assistant", "content": [
            reasoning(None),
            {"type": "tool_use", "id": "c", "name": "bash", "input": {}},
        ]})];
        assert_eq!(kinds(&input(&h, true)), ["function_call"]);
        // A thinking block from another client has no item at all.
        let h = [json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "x", "signature": "s"},
            {"type": "text", "text": "hi"},
        ]})];
        assert_eq!(kinds(&input(&h, true)), ["message"]);
        // A turn of reasoning alone has nothing to send, also in the middle of a history.
        let h = [
            json!({"role": "assistant", "content": [reasoning(Some("e"))]}),
            json!({"role": "user", "content": "go on"}),
        ];
        assert_eq!(kinds(&input(&h, true)), ["message"]);
    }

    #[test]
    fn body_maps_the_options() {
        let defs = [json!({
            "name": "bash",
            "description": "Run a command",
            "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}},
            "eager_input_streaming": true,
            "cache_control": {"type": "ephemeral"},
        })];
        let h = history();
        let req = Request {
            system: "sys",
            tools: &defs,
            messages: &h,
        };
        let b = body(&req, &opts());
        assert_eq!(b["model"], "m");
        assert_eq!(b["stream"], true);
        assert_eq!(b["store"], false);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(b["reasoning"], json!({"summary": "auto"}));
        assert_eq!(b["tool_choice"], "auto");
        assert_eq!(b["parallel_tool_calls"], true);
        assert_eq!(
            b["tools"][0],
            json!({"type": "function", "name": "bash", "description": "Run a command",
                   "parameters": {"type": "object", "properties": {"command": {"type": "string"}}},
                   "strict": false})
        );
        for gone in [
            "max_output_tokens",
            "max_tokens",
            "prompt_cache_key",
            "previous_response_id",
            "temperature",
            "system",
            "messages",
        ] {
            assert!(b.get(gone).is_none(), "{gone}");
        }
        assert!(!b.to_string().contains("cache_control"));

        let o = BodyOptions {
            max_output_tokens: Some(4096),
            effort: Some("xhigh"),
            echo_reasoning: false,
            reasoning_summary: false,
            prompt_cache_key: Some("ses_1"),
            instructions: Instructions::DeveloperMessage,
            ..opts()
        };
        let b = body(&req, &o);
        assert_eq!(b["max_output_tokens"], 4096);
        assert_eq!(b["reasoning"], json!({"effort": "xhigh"}));
        assert_eq!(b["prompt_cache_key"], "ses_1");
        assert!(b.get("include").is_none() && b.get("instructions").is_none());
        assert_eq!(
            b["input"][0],
            json!({"type": "message", "role": "developer",
                   "content": [{"type": "input_text", "text": "sys"}]})
        );
        assert_eq!(b["input"][1]["role"], "user");

        // No tools: no tool fields; nothing to say about reasoning: no `reasoning`.
        let req = Request {
            system: "",
            tools: &[],
            messages: &h,
        };
        let o = BodyOptions {
            reasoning_summary: false,
            ..opts()
        };
        let b = body(&req, &o);
        for gone in [
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "instructions",
        ] {
            assert!(b.get(gone).is_none(), "{gone}");
        }
    }
}
