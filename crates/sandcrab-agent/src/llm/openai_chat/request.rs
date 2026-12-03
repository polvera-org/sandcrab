//! Engine history (Anthropic-shaped blocks) → a Chat Completions request body.
//!
//! | Engine (Anthropic shape) | Chat Completions |
//! | --- | --- |
//! | system prompt | first message, `role: "system"` |
//! | tool `{name, description, input_schema}` | `{type: "function", function: {name, description, parameters}}` |
//! | user text | `role: "user"`, string `content` (parts when images are present) |
//! | user `image` block | `image_url` part (`data:` URL for base64 sources) |
//! | user `tool_result` block | `role: "tool"`, `tool_call_id`, text `content`; its images move to a following user message |
//! | assistant `text` blocks | `content` (joined) |
//! | assistant `tool_use` blocks | `tool_calls[]`, `arguments` as a JSON string |
//! | assistant `thinking` block | dropped; with `echo_reasoning`, its `reasoning_details` unchanged, else its text in the field it arrived in |
//! | other assistant blocks (`redacted_thinking`, `fallback`, server tools) | dropped |

use serde_json::{Map, Value, json};

/// What shapes the body besides the conversation.
#[derive(Debug, Clone, Copy)]
pub struct BodyOptions<'a> {
    pub model: &'a str,
    pub max_tokens: Option<u32>,
    /// The engine's effort (`low` .. `max`); sent as `reasoning_effort`.
    pub effort: Option<&'a str>,
    pub echo_reasoning: bool,
    pub cache_control: bool,
}

/// The field reasoning is sent back in when a block does not say where it came from.
pub const DEFAULT_REASONING_FIELD: &str = "reasoning_content";

/// `xhigh` and `max` have no portable equivalent: they become `high`.
#[must_use]
pub fn reasoning_effort(effort: &str) -> &'static str {
    match effort {
        "low" => "low",
        "medium" => "medium",
        _ => "high",
    }
}

/// Anthropic tool definitions → `tools` (function calling).
#[must_use]
pub fn tools(defs: &[Value]) -> Vec<Value> {
    defs.iter()
        .map(|d| {
            let mut f = Map::new();
            f.insert("name".into(), d["name"].clone());
            if let Some(desc) = d["description"].as_str() {
                f.insert("description".into(), desc.into());
            }
            let schema = match &d["input_schema"] {
                Value::Null => json!({"type": "object", "properties": {}}),
                s => s.clone(),
            };
            f.insert("parameters".into(), schema);
            json!({"type": "function", "function": f})
        })
        .collect()
}

fn image_part(block: &Value) -> Value {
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
        Some(url) => json!({"type": "image_url", "image_url": {"url": url}}),
        None => json!({"type": "text", "text": "[image omitted: unsupported source]"}),
    }
}

fn text_part(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

/// A `tool_result`'s content: its text, and its images as parts.
fn tool_result_content(content: &Value) -> (String, Vec<Value>) {
    match content {
        Value::String(s) => (s.clone(), Vec::new()),
        Value::Array(blocks) => {
            let mut text = Vec::new();
            let mut images = Vec::new();
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => text.push(b["text"].as_str().unwrap_or_default()),
                    Some("image") => images.push(image_part(b)),
                    _ => {}
                }
            }
            (text.join("\n"), images)
        }
        _ => (String::new(), Vec::new()),
    }
}

/// `parts` as message content: a plain string when there is only text.
fn content_of(parts: Vec<Value>) -> Value {
    if parts.iter().all(|p| p["type"] == "text") {
        let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
        Value::String(texts.join("\n\n"))
    } else {
        Value::Array(parts)
    }
}

fn user_messages(content: &Value, out: &mut Vec<Value>) {
    let blocks = match content {
        Value::String(s) => {
            out.push(json!({"role": "user", "content": s}));
            return;
        }
        Value::Array(b) => b,
        _ => return,
    };
    // Tool results first: they must directly follow the assistant message that called.
    let mut parts = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => parts.push(text_part(b["text"].as_str().unwrap_or_default())),
            Some("image") => parts.push(image_part(b)),
            Some("tool_result") => {
                let id = b["tool_use_id"].as_str().unwrap_or_default();
                let (text, images) = tool_result_content(&b["content"]);
                out.push(json!({"role": "tool", "tool_call_id": id, "content": text}));
                if !images.is_empty() {
                    // A tool message carries text only.
                    parts.push(text_part(&format!("[image(s) returned by tool call {id}]")));
                    parts.extend(images);
                }
            }
            _ => {}
        }
    }
    if !parts.is_empty() {
        out.push(json!({"role": "user", "content": content_of(parts)}));
    }
}

fn assistant_message(content: &Value, echo_reasoning: bool, out: &mut Vec<Value>) {
    let blocks = match content {
        Value::String(s) => {
            out.push(json!({"role": "assistant", "content": s}));
            return;
        }
        Value::Array(b) => b,
        _ => return,
    };
    let mut text = Vec::new();
    let mut calls = Vec::new();
    let mut reasoning: Option<(String, String)> = None;
    let mut details = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                let t = b["text"].as_str().unwrap_or_default();
                if !t.is_empty() {
                    text.push(t);
                }
            }
            Some("tool_use") => calls.push(json!({
                "id": b["id"],
                "type": "function",
                "function": {
                    "name": b["name"],
                    "arguments": match &b["input"] {
                        Value::Null => "{}".to_owned(),
                        v => v.to_string(),
                    },
                },
            })),
            Some("thinking") if echo_reasoning => {
                if let Some(d) = b["reasoning_details"].as_array() {
                    details.extend(d.iter().cloned());
                }
                let t = b["thinking"].as_str().unwrap_or_default();
                let field = b["reasoning_field"]
                    .as_str()
                    .unwrap_or(DEFAULT_REASONING_FIELD);
                match &mut reasoning {
                    Some((_, all)) => all.push_str(t),
                    None => reasoning = Some((field.to_owned(), t.to_owned())),
                }
            }
            _ => {}
        }
    }
    if text.is_empty() && calls.is_empty() {
        return; // nothing this API can carry (reasoning only)
    }
    let mut m = Map::new();
    m.insert("role".into(), "assistant".into());
    m.insert(
        "content".into(),
        if text.is_empty() {
            Value::Null
        } else {
            Value::String(text.join("\n\n"))
        },
    );
    if !calls.is_empty() {
        m.insert("tool_calls".into(), Value::Array(calls));
    }
    if !details.is_empty() {
        // The structured form carries what the plain text cannot (signatures, encrypted
        // reasoning): it goes back as it came, in order, instead of the text.
        m.insert("reasoning_details".into(), Value::Array(details));
    } else if let Some((field, t)) = reasoning.filter(|(_, t)| !t.is_empty()) {
        m.insert(field, Value::String(t));
    }
    out.push(Value::Object(m));
}

/// Mark the last text part of `msg` as a cache breakpoint (string content becomes parts).
fn add_breakpoint(msg: &mut Value) {
    let mark = json!({"type": "ephemeral"});
    match &mut msg["content"] {
        Value::String(s) => {
            let t = std::mem::take(s);
            msg["content"] = json!([{"type": "text", "text": t, "cache_control": mark}]);
        }
        Value::Array(parts) => {
            if let Some(p) = parts.iter_mut().rev().find(|p| p["type"] == "text") {
                p["cache_control"] = mark;
            }
        }
        _ => {}
    }
}

/// System prompt and engine history → `messages`.
#[must_use]
pub fn messages(system: &str, history: &[Value], echo_reasoning: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(history.len() + 1);
    if !system.is_empty() {
        out.push(json!({"role": "system", "content": system}));
    }
    for m in history {
        match m["role"].as_str() {
            Some("user") => user_messages(&m["content"], &mut out),
            Some("assistant") => assistant_message(&m["content"], echo_reasoning, &mut out),
            _ => {}
        }
    }
    out
}

/// The request body. Streaming, with usage in the last chunk.
#[must_use]
pub fn body(req: &crate::llm::Request<'_>, o: &BodyOptions<'_>) -> Value {
    let mut msgs = messages(req.system, req.messages, o.echo_reasoning);
    if o.cache_control {
        // The same two breakpoints the Anthropic client sets: the system prompt (stable)
        // and the end of the history (growing).
        if let Some(first) = msgs.first_mut().filter(|m| m["role"] == "system") {
            add_breakpoint(first);
        }
        if let Some(last) = msgs
            .iter_mut()
            .rev()
            .find(|m| m["role"] == "user" || m["role"] == "tool")
        {
            add_breakpoint(last);
        }
    }
    let mut b = json!({
        "model": o.model,
        "messages": msgs,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    let obj = b.as_object_mut().expect("object literal");
    if !req.tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools(req.tools)));
    }
    if let Some(n) = o.max_tokens {
        obj.insert("max_tokens".into(), n.into());
    }
    if let Some(e) = o.effort {
        obj.insert("reasoning_effort".into(), reasoning_effort(e).into());
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Request;

    fn opts() -> BodyOptions<'static> {
        BodyOptions {
            model: "m",
            max_tokens: None,
            effort: None,
            echo_reasoning: false,
            cache_control: false,
        }
    }

    fn history() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "list the files"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "I should look.", "reasoning_field": "reasoning"},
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
    fn history_becomes_chat_messages() {
        let m = messages("sys", &history(), false);
        let roles: Vec<&str> = m.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "tool", "tool", "user"]
        );
        assert_eq!(m[0]["content"], "sys");
        assert_eq!(m[1]["content"], "list the files");

        let a = &m[2];
        assert_eq!(a["content"], "Looking.");
        assert_eq!(a["tool_calls"][0]["id"], "call_1");
        assert_eq!(a["tool_calls"][0]["type"], "function");
        assert_eq!(a["tool_calls"][0]["function"]["name"], "bash");
        // Arguments travel as a JSON string.
        let args = a["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(args).unwrap(),
            json!({"command": "ls"})
        );
        assert_eq!(a["tool_calls"][1]["id"], "call_2");
        // Reasoning is not sent back unless asked for.
        assert!(a.get("reasoning").is_none() && a.get("reasoning_content").is_none());

        assert_eq!(
            m[3],
            json!({"role": "tool", "tool_call_id": "call_1", "content": "a.png\nb.txt"})
        );
        assert_eq!(m[4]["content"], "a.png 2x2");
        // The tool's image follows in a user message, then the user's own text.
        let parts = m[5]["content"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "[image(s) returned by tool call call_2]");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAAA");
        assert_eq!(parts[2]["text"], "and now?");
    }

    #[test]
    fn reasoning_is_echoed_only_on_request_in_its_own_field() {
        let m = messages("", &history(), true);
        assert_eq!(m[0]["role"], "user", "no empty system message");
        assert_eq!(m[1]["reasoning"], "I should look.");
        let h = [json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "a"},
            {"type": "thinking", "thinking": "b"},
            {"type": "tool_use", "id": "c", "name": "bash", "input": {}},
        ]})];
        let m = messages("", &h, true);
        assert_eq!(m[0]["reasoning_content"], "ab");
        assert_eq!(m[0]["content"], Value::Null);
        // Structured details go back as they came, in order, instead of the text.
        let h = [json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "a", "reasoning_field": "reasoning", "reasoning_details": [
                {"type": "reasoning.text", "text": "a", "signature": "s1", "index": 0},
            ]},
            {"type": "text", "text": "between"},
            {"type": "thinking", "thinking": "", "reasoning_field": "reasoning", "reasoning_details": [
                {"type": "reasoning.encrypted", "data": "QUJD", "index": 1},
            ]},
            {"type": "tool_use", "id": "c", "name": "bash", "input": {}},
        ]})];
        let m = messages("", &h, true);
        assert_eq!(
            m[0]["reasoning_details"],
            json!([
                {"type": "reasoning.text", "text": "a", "signature": "s1", "index": 0},
                {"type": "reasoning.encrypted", "data": "QUJD", "index": 1},
            ])
        );
        assert!(m[0].get("reasoning").is_none());
        assert!(
            messages("", &h, false)[0]
                .get("reasoning_details")
                .is_none()
        );
        // An assistant turn of reasoning alone has nothing to send.
        let h = [json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "a"}]})];
        assert!(messages("", &h, false).is_empty());
    }

    #[test]
    fn body_drops_anthropic_features_and_maps_the_rest() {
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
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert_eq!(
            b["tools"][0],
            json!({"type": "function", "function": {
                "name": "bash",
                "description": "Run a command",
                "parameters": {"type": "object", "properties": {"command": {"type": "string"}}},
            }})
        );
        for gone in [
            "max_tokens",
            "reasoning_effort",
            "thinking",
            "fallbacks",
            "cache_control",
            "system",
            "output_config",
        ] {
            assert!(b.get(gone).is_none(), "{gone}");
        }
        assert!(!b.to_string().contains("cache_control"));
        assert!(!b.to_string().contains("eager_input_streaming"));

        let o = BodyOptions {
            max_tokens: Some(4096),
            effort: Some("xhigh"),
            ..opts()
        };
        let b = body(&req, &o);
        assert_eq!(b["max_tokens"], 4096);
        assert_eq!(b["reasoning_effort"], "high");
        assert_eq!(reasoning_effort("low"), "low");
        assert_eq!(reasoning_effort("medium"), "medium");
        assert_eq!(reasoning_effort("max"), "high");

        // No tools: no `tools` key (some servers reject an empty list).
        let req = Request {
            system: "sys",
            tools: &[],
            messages: &h,
        };
        assert!(body(&req, &opts()).get("tools").is_none());
    }

    #[test]
    fn cache_breakpoints_are_an_option() {
        let h = [
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "c", "name": "bash", "input": {}},
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c", "content": "out"},
            ]}),
        ];
        let req = Request {
            system: "sys",
            tools: &[],
            messages: &h,
        };
        let o = BodyOptions {
            cache_control: true,
            ..opts()
        };
        let b = body(&req, &o);
        let m = b["messages"].as_array().unwrap();
        assert_eq!(
            m[0]["content"],
            json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}])
        );
        assert_eq!(m[1]["content"], "hi", "only the system prompt and the end");
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(m[3]["content"][0]["text"], "out");
    }
}
