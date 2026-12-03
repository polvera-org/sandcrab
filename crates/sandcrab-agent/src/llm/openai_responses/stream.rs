//! Responses API stream events → the engine's events and an Anthropic-shaped message.
//!
//! | Responses API event | Engine (Anthropic shape) |
//! | --- | --- |
//! | first event (`response.created`) | [`LlmEvent::Started`]; `response.id`, `response.model` |
//! | `response.output_item.added`, item `function_call` | a `tool_use` block opens (`id` = `call_id`) |
//! | `response.function_call_arguments.delta` / `.done` | the call's arguments, collected |
//! | `response.output_item.done`, item `function_call` | the `tool_use` block is finished: `input` parsed, the tool may start |
//! | `response.output_item.added`, item `reasoning` | a `thinking` block opens |
//! | `response.reasoning_summary_text.delta` (also `response.reasoning_text.delta`) | [`LlmEvent::ThinkingDelta`], the block's `thinking` text |
//! | `response.output_item.done`, item `reasoning` | the block is finished; the item is stored unchanged under `responses_item` for the echo |
//! | `response.output_text.delta` (also `response.refusal.delta`) | `text` block, [`LlmEvent::TextDelta`] |
//! | `response.output_item.done`, item `message` | the `text` block is finished |
//! | `response.completed` | `stop_reason` `tool_use` when a function was called, else `end_turn` (`refusal` after a refusal part) |
//! | `response.incomplete`, reason `max_output_tokens` / `content_filter` | `stop_reason` `max_tokens` / `refusal` |
//! | `usage.input_tokens`, `output_tokens`, `input_tokens_details.cached_tokens` / `cache_write_tokens` | `input_tokens` (uncached), `output_tokens`, `cache_read_input_tokens` / `cache_creation_input_tokens` |
//! | `response.failed`, `error` | [`LlmError::StreamApi`] |
//! | other items (hosted tool calls) and other events | ignored |

use serde_json::{Map, Value, json};

use super::request::REASONING_ITEM_KEY;
use crate::llm::openai_chat::KIND_NO_CREDITS;
use crate::llm::sse::{SseFrame, SseParser};
use crate::llm::{EventSink, LlmError, LlmEvent, Response, Usage};

/// Responses `usage` → [`Usage`]. Cached and cache-write tokens are part of `input_tokens`
/// there and separate here.
#[must_use]
pub fn usage(v: &Value) -> Usage {
    let details = &v["input_tokens_details"];
    let cached = details["cached_tokens"].as_u64().unwrap_or(0);
    let written = details["cache_write_tokens"].as_u64().unwrap_or(0);
    Usage {
        input_tokens: v["input_tokens"]
            .as_u64()
            .unwrap_or(0)
            .saturating_sub(cached)
            .saturating_sub(written),
        output_tokens: v["output_tokens"].as_u64().unwrap_or(0),
        cache_creation_input_tokens: written,
        cache_read_input_tokens: cached,
        cost_nanousd: None,
    }
}

/// A failure reported inside the stream (`response.failed`, `error`). Kinds are normalized
/// so that overloads and rate limits are retried like the other clients', an exhausted
/// allowance is not, and a rejected request is seen as one.
#[must_use]
pub fn stream_failure(code: Option<&str>, kind: Option<&str>, message: &str) -> LlmError {
    let named = code.or(kind).unwrap_or("unknown");
    let normal = match named {
        "rate_limit_exceeded" | "rate_limit_error" => "rate_limit_error",
        "server_error" | "internal_error" | "internal_server_error" | "api_error" => "api_error",
        "server_is_overloaded" | "overloaded_error" | "slow_down" | "service_unavailable" => {
            "overloaded_error"
        }
        "insufficient_quota"
        | "usage_limit_reached"
        | "usage_not_included"
        | "subscription_sharing_usage_limit_exceeded"
        | "subscription_sharing_usage_unavailable" => KIND_NO_CREDITS,
        // Kept apart from the other rejections: the history is fine, only too long.
        "context_length_exceeded" => crate::llm::KIND_CONTEXT,
        "invalid_prompt" | "invalid_request_error" => "invalid_request_error",
        other => other,
    };
    let message: String = if normal == named || message.contains(named) {
        message.chars().take(500).collect()
    } else {
        format!("{named}: {message}").chars().take(500).collect()
    };
    LlmError::StreamApi {
        kind: normal.to_owned(),
        message,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Message,
    Reasoning,
    FunctionCall,
    /// An item this client has no block for (a hosted tool call).
    Other,
}

#[derive(Debug)]
struct Slot {
    /// `output_index` on the wire.
    output: u64,
    kind: Kind,
    /// Index in [`Response::content`], once the item has a block.
    block: Option<usize>,
    args: String,
    closed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Terminal {
    Completed,
    /// `incomplete_details.reason`.
    Incomplete(String),
}

/// Builds a [`Response`] from stream events.
#[derive(Debug, Default)]
pub struct ResponsesAccumulator {
    resp: Response,
    started: bool,
    slots: Vec<Slot>,
    refused: bool,
    terminal: Option<Terminal>,
}

fn append(block: &mut Value, key: &str, s: &str) {
    if let Some(Value::String(t)) = block.get_mut(key) {
        t.push_str(s);
    }
}

fn kind_of(item: &Value) -> Kind {
    match item["type"].as_str() {
        Some("message") => Kind::Message,
        Some("reasoning") => Kind::Reasoning,
        Some("function_call") => Kind::FunctionCall,
        _ => Kind::Other,
    }
}

/// The text of a message item's content parts (`output_text`, `refusal`).
fn message_text(item: &Value) -> (String, bool) {
    let mut text = String::new();
    let mut refused = false;
    for part in item["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("output_text") => text.push_str(part["text"].as_str().unwrap_or_default()),
            Some("refusal") => {
                refused = true;
                text.push_str(part["refusal"].as_str().unwrap_or_default());
            }
            _ => {}
        }
    }
    (text, refused)
}

/// The summary text of a reasoning item, paragraphs apart.
fn summary_text(item: &Value) -> String {
    let parts: Vec<&str> = item["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .filter(|t| !t.is_empty())
        .collect();
    parts.join("\n\n")
}

impl ResponsesAccumulator {
    fn head(&mut self, response: &Value) {
        if let Some(id) = response["id"].as_str().filter(|s| !s.is_empty()) {
            self.resp.id = id.to_owned();
        }
        if let Some(m) = response["model"].as_str().filter(|s| !s.is_empty()) {
            self.resp.model = m.to_owned();
        }
        if response["usage"].is_object() {
            self.resp.usage = usage(&response["usage"]);
        }
    }

    fn slot(&mut self, output: u64, kind: Kind) -> usize {
        match self.slots.iter().position(|s| s.output == output) {
            Some(i) => i,
            None => {
                self.slots.push(Slot {
                    output,
                    kind,
                    block: None,
                    args: String::new(),
                    closed: false,
                });
                self.slots.len() - 1
            }
        }
    }

    /// The slot's block, opened on first use.
    fn block(&mut self, slot: usize, item: &Value, sink: &mut dyn EventSink) -> usize {
        if let Some(b) = self.slots[slot].block {
            return b;
        }
        let index = self.resp.content.len();
        let (block, name) = match self.slots[slot].kind {
            Kind::Reasoning => (json!({"type": "thinking", "thinking": ""}), "thinking"),
            Kind::FunctionCall => {
                // The engine pairs the result by this id: the call id, not the item id.
                let id = [&item["call_id"], &item["id"]]
                    .into_iter()
                    .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
                    .map_or_else(|| crate::llm::synthetic_call_id(index), str::to_owned);
                (
                    json!({
                        "type": "tool_use",
                        "id": id,
                        "name": item["name"].as_str().unwrap_or_default(),
                        "input": {},
                    }),
                    "tool_use",
                )
            }
            Kind::Message | Kind::Other => (json!({"type": "text", "text": ""}), "text"),
        };
        self.resp.content.push(block);
        self.slots[slot].block = Some(index);
        sink.on_event(LlmEvent::BlockStart {
            index,
            kind: name.into(),
        });
        index
    }

    fn item_added(&mut self, ev: &Value, sink: &mut dyn EventSink) {
        let item = &ev["item"];
        let kind = kind_of(item);
        let output = ev["output_index"]
            .as_u64()
            .unwrap_or(self.slots.len() as u64);
        let slot = self.slot(output, kind);
        // A message gets its block with its first text, so an empty one leaves none.
        if matches!(kind, Kind::Reasoning | Kind::FunctionCall) {
            self.block(slot, item, sink);
        }
    }

    fn text_delta(&mut self, ev: &Value, sink: &mut dyn EventSink) {
        let Some(t) = ev["delta"].as_str().filter(|t| !t.is_empty()) else {
            return;
        };
        let output = ev["output_index"].as_u64().unwrap_or(0);
        let slot = self.slot(output, Kind::Message);
        if self.slots[slot].kind != Kind::Message {
            return;
        }
        let b = self.block(slot, &Value::Null, sink);
        append(&mut self.resp.content[b], "text", t);
        sink.on_event(LlmEvent::TextDelta(t.to_owned()));
    }

    fn thinking_delta(&mut self, ev: &Value, t: &str, sink: &mut dyn EventSink) {
        if t.is_empty() {
            return;
        }
        let output = ev["output_index"].as_u64().unwrap_or(0);
        let slot = self.slot(output, Kind::Reasoning);
        if self.slots[slot].kind != Kind::Reasoning {
            return;
        }
        let b = self.block(slot, &Value::Null, sink);
        append(&mut self.resp.content[b], "thinking", t);
        sink.on_event(LlmEvent::ThinkingDelta(t.to_owned()));
    }

    /// A new summary part: a paragraph break when text came before it.
    fn summary_part(&mut self, ev: &Value, sink: &mut dyn EventSink) {
        let output = ev["output_index"].as_u64().unwrap_or(0);
        let has_text = self
            .slots
            .iter()
            .find(|s| s.output == output && s.kind == Kind::Reasoning)
            .and_then(|s| s.block)
            .is_some_and(|b| {
                self.resp.content[b]["thinking"]
                    .as_str()
                    .is_some_and(|t| !t.is_empty())
            });
        if has_text {
            self.thinking_delta(ev, "\n\n", sink);
        }
    }

    fn arguments(&mut self, ev: &Value, whole: bool) {
        let output = ev["output_index"].as_u64().unwrap_or(0);
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.output == output && s.kind == Kind::FunctionCall)
        else {
            return;
        };
        if whole {
            if let Some(a) = ev["arguments"].as_str() {
                a.clone_into(&mut slot.args);
            }
        } else if let Some(d) = ev["delta"].as_str() {
            slot.args.push_str(d);
        }
    }

    /// Finish one slot's block and report it. `item` is the finished item when the server
    /// sent one (`Null` when the stream was cut before it).
    fn close(&mut self, slot: usize, item: &Value, sink: &mut dyn EventSink) {
        if std::mem::replace(&mut self.slots[slot].closed, true) {
            return;
        }
        let mut invalid_input = None;
        match self.slots[slot].kind {
            Kind::Other => return,
            Kind::Message => {
                let (text, refused) = message_text(item);
                self.refused |= refused;
                if self.slots[slot].block.is_none() {
                    if text.is_empty() {
                        return;
                    }
                    // No deltas were streamed: the finished item has the text.
                    let b = self.block(slot, item, sink);
                    append(&mut self.resp.content[b], "text", &text);
                    sink.on_event(LlmEvent::TextDelta(text));
                }
            }
            Kind::Reasoning => {
                let b = self.block(slot, item, sink);
                let block = &mut self.resp.content[b];
                if block["thinking"].as_str().is_some_and(str::is_empty) {
                    let text = summary_text(item);
                    if !text.is_empty() {
                        append(block, "thinking", &text);
                        sink.on_event(LlmEvent::ThinkingDelta(text));
                    }
                }
                if item.is_object() {
                    // Kept as it arrived: the encrypted content goes back with the history.
                    self.resp.content[b][REASONING_ITEM_KEY] = item.clone();
                }
            }
            Kind::FunctionCall => {
                let b = self.block(slot, item, sink);
                if let Some(a) = item["arguments"].as_str() {
                    a.clone_into(&mut self.slots[slot].args);
                }
                let args = &self.slots[slot].args;
                let block = &mut self.resp.content[b];
                if block["name"].as_str().is_some_and(str::is_empty)
                    && let Some(n) = item["name"].as_str()
                {
                    block["name"] = n.into();
                }
                let parsed = if args.trim().is_empty() {
                    Some(Value::Object(Map::new()))
                } else {
                    serde_json::from_str::<Value>(args)
                        .ok()
                        .filter(Value::is_object)
                };
                match parsed {
                    Some(v) => block["input"] = v,
                    None => {
                        let id = block["id"].as_str().unwrap_or_default().to_owned();
                        self.resp.invalid_tool_inputs.insert(id, args.clone());
                        invalid_input = Some(args.clone());
                    }
                }
            }
        }
        if let Some(index) = self.slots[slot].block {
            sink.on_event(LlmEvent::BlockStop {
                index,
                block: self.resp.content[index].clone(),
                invalid_input,
            });
        }
    }

    fn item_done(&mut self, output: u64, item: &Value, sink: &mut dyn EventSink) {
        let slot = self.slot(output, kind_of(item));
        self.close(slot, item, sink);
    }

    /// The terminal event's response object: head, usage, and any output item the stream
    /// did not announce on its own.
    fn terminal(&mut self, response: &Value, sink: &mut dyn EventSink) {
        self.head(response);
        for (i, item) in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if !self.slots.iter().any(|s| s.output == i as u64) {
                self.item_done(i as u64, item, sink);
            }
        }
    }

    /// Apply one decoded event.
    pub fn apply(&mut self, ev: &Value, sink: &mut dyn EventSink) -> Result<(), LlmError> {
        let kind = ev["type"].as_str().unwrap_or_default();
        if kind == "error" || (kind.is_empty() && !ev["error"].is_null()) {
            // Flat (`{type, code, message}`) or nested (`{error: {...}}`).
            let e = if ev["error"].is_object() {
                &ev["error"]
            } else {
                ev
            };
            return Err(stream_failure(
                e["code"].as_str(),
                e["type"].as_str().filter(|t| *t != "error"),
                e["message"].as_str().unwrap_or_default(),
            ));
        }
        if !std::mem::replace(&mut self.started, true) {
            sink.on_event(LlmEvent::Started);
        }
        if self.terminal.is_some() {
            return Ok(()); // nothing after the terminal event changes the message
        }
        match kind {
            "response.created" | "response.in_progress" => self.head(&ev["response"]),
            "response.output_item.added" => self.item_added(ev, sink),
            "response.output_text.delta" => self.text_delta(ev, sink),
            "response.refusal.delta" => {
                self.refused = true;
                self.text_delta(ev, sink);
            }
            "response.reasoning_summary_part.added" => self.summary_part(ev, sink),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let t = ev["delta"].as_str().unwrap_or_default().to_owned();
                self.thinking_delta(ev, &t, sink);
            }
            "response.function_call_arguments.delta" => self.arguments(ev, false),
            "response.function_call_arguments.done" => self.arguments(ev, true),
            "response.output_item.done" => {
                let output = ev["output_index"]
                    .as_u64()
                    .unwrap_or(self.slots.len() as u64);
                self.item_done(output, &ev["item"], sink);
            }
            "response.completed" => {
                self.terminal(&ev["response"], sink);
                self.terminal = Some(Terminal::Completed);
            }
            "response.incomplete" => {
                self.terminal(&ev["response"], sink);
                let reason = ev["response"]["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or_default();
                self.terminal = Some(Terminal::Incomplete(reason.to_owned()));
            }
            "response.failed" => {
                let e = &ev["response"]["error"];
                return Err(stream_failure(
                    e["code"].as_str(),
                    e["type"].as_str(),
                    e["message"].as_str().unwrap_or("the response failed"),
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Decode and apply one SSE frame. The event name is also in the data's `type`.
    pub fn apply_frame(&mut self, f: &SseFrame, sink: &mut dyn EventSink) -> Result<(), LlmError> {
        let data = f.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("bad event JSON: {e}")))?;
        self.apply(&v, sink)
    }

    /// The terminal event (`response.completed` / `response.incomplete`) was received.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.terminal.is_some()
    }

    /// The message. A stream that ended without a terminal event was cut.
    pub fn finish(mut self, sink: &mut dyn EventSink) -> Result<Response, LlmError> {
        let Some(terminal) = self.terminal.take() else {
            return Err(LlmError::Stream(
                "stream ended before response.completed".into(),
            ));
        };
        // Items an incomplete response left open: reported as they stand.
        for slot in 0..self.slots.len() {
            self.close(slot, &Value::Null, sink);
        }
        let called = self.resp.content.iter().any(|b| b["type"] == "tool_use");
        let stop = match &terminal {
            Terminal::Incomplete(r) if r == "max_output_tokens" => "max_tokens",
            Terminal::Incomplete(r) if r == "content_filter" => "refusal",
            _ if called => "tool_use",
            _ if self.refused => "refusal",
            _ => "end_turn",
        };
        self.resp.stop_reason = Some(stop.to_owned());
        if let Terminal::Incomplete(reason) = terminal {
            self.resp.stop_details = Some(json!({"incomplete_reason": reason}));
        }
        Ok(self.resp)
    }
}

/// Parse a whole stream body (tests, fixtures).
pub fn parse_stream(
    body: &[u8],
    chunk: usize,
    sink: &mut dyn EventSink,
) -> Result<Response, LlmError> {
    let mut p = SseParser::default();
    let mut acc = ResponsesAccumulator::default();
    for c in body.chunks(chunk.max(1)) {
        for f in p.feed(c) {
            acc.apply_frame(&f, sink)?;
        }
    }
    if let Some(f) = p.finish() {
        acc.apply_frame(&f, sink)?;
    }
    acc.finish(sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::NoopSink;

    /// Hand-written from the API reference (see the first lines of each file): synthetic.
    macro_rules! synthetic {
        ($path:literal) => {
            include_str!(concat!(
                "../../../tests/fixtures/openai-responses/synthetic/",
                $path
            ))
        };
    }

    #[derive(Default)]
    struct Rec(Vec<String>, Vec<Value>);
    impl EventSink for Rec {
        fn on_event(&mut self, ev: LlmEvent) {
            match ev {
                LlmEvent::Started => self.0.push("started".into()),
                LlmEvent::TextDelta(t) => self.0.push(format!("text:{t}")),
                LlmEvent::ThinkingDelta(t) => self.0.push(format!("think:{t}")),
                LlmEvent::BlockStart { index, kind } => {
                    self.0.push(format!("start:{index}:{kind}"));
                }
                LlmEvent::BlockStop { index, block, .. } => {
                    self.0.push(format!("stop:{index}"));
                    self.1.push(block);
                }
                _ => {}
            }
        }
    }

    fn tool_use(id: &str, name: &str, input: Value) -> Value {
        json!({"type": "tool_use", "id": id, "name": name, "input": input})
    }

    #[test]
    fn a_tool_call_with_reasoning_assembles_at_any_chunking() {
        for chunk in [1, 7, 64, 100_000] {
            let mut rec = Rec::default();
            let body = synthetic!("tool_call.sse");
            let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
            assert_eq!(r.id, "resp_fixture_1");
            assert_eq!(r.model, "gpt-fixture");
            assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
            let kinds: Vec<&str> = r
                .content
                .iter()
                .map(|b| b["type"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, ["thinking", "tool_use"]);
            assert_eq!(
                r.content[0]["thinking"],
                "The user wants a listing.\n\nI will run ls."
            );
            // The reasoning item is stored as it arrived.
            let item = &r.content[0][REASONING_ITEM_KEY];
            assert_eq!(item["id"], "rs_fixture_1");
            assert_eq!(item["encrypted_content"], "gAAAAABfixture-encrypted-1");
            assert_eq!(item["summary"].as_array().unwrap().len(), 2);
            assert_eq!(
                r.content[1],
                tool_use("call_fixture_1", "bash", json!({"command": "ls /work"}))
            );
            assert!(r.invalid_tool_inputs.is_empty());
            assert_eq!(rec.1, r.content, "finished blocks are the message");
            let mut names = rec.0.clone();
            names.retain(|n| !n.starts_with("think:"));
            assert_eq!(
                names,
                [
                    "started",
                    "start:0:thinking",
                    "stop:0",
                    "start:1:tool_use",
                    "stop:1"
                ]
            );
            let shown: String = rec
                .0
                .iter()
                .filter_map(|e| e.strip_prefix("think:"))
                .collect();
            assert_eq!(shown, "The user wants a listing.\n\nI will run ls.");
            assert_eq!(
                r.usage,
                Usage {
                    input_tokens: 83,
                    output_tokens: 41,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    cost_nanousd: None,
                }
            );
        }
    }

    /// Two calls in one response, their argument pieces interleaved; each block is finished
    /// when its own item is done.
    #[test]
    fn parallel_function_calls_assemble() {
        for chunk in [1, 13, 100_000] {
            let mut rec = Rec::default();
            let body = synthetic!("parallel_tool_calls.sse");
            let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
            assert_eq!(
                r.content,
                [
                    json!({"type": "text", "text": "I'll check both."}),
                    tool_use(
                        "call_a1",
                        "bash",
                        json!({"command": "ls -la /work", "timeout_ms": 5000})
                    ),
                    tool_use("call_b2", "file_read", json!({"path": "/work/README.md"})),
                ]
            );
            assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
            let mut names = rec.0.clone();
            names.retain(|n| !n.starts_with("text:"));
            assert_eq!(
                names,
                [
                    "started",
                    "start:0:text",
                    "stop:0",
                    "start:1:tool_use",
                    "start:2:tool_use",
                    "stop:1",
                    "stop:2"
                ]
            );
            // 1200 prompt tokens: 1000 read from the cache, 72 written, 128 plain.
            assert_eq!(
                (
                    r.usage.input_tokens,
                    r.usage.cache_read_input_tokens,
                    r.usage.cache_creation_input_tokens,
                    r.usage.output_tokens
                ),
                (128, 1000, 72, 58)
            );
            assert_eq!(r.usage.prompt_tokens(), 1200);
        }
    }

    #[test]
    fn a_text_answer_ends_the_turn() {
        let mut rec = Rec::default();
        let body = synthetic!("final_text.sse");
        let r = parse_stream(body.as_bytes(), 9, &mut rec).unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("end_turn"));
        let kinds: Vec<&str> = r
            .content
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["thinking", "text"]);
        assert_eq!(r.content[1]["text"], "`/work` holds `a.png` and `b.txt`.");
        assert_eq!(rec.1, r.content);
        assert_eq!(r.usage.cache_read_input_tokens, 64);
    }

    fn feed(events: &[Value]) -> Result<Response, LlmError> {
        let mut acc = ResponsesAccumulator::default();
        for e in events {
            acc.apply(e, &mut NoopSink)?;
        }
        acc.finish(&mut NoopSink)
    }

    fn completed(output: Value) -> Value {
        json!({"type": "response.completed", "response": {
            "id": "r", "model": "m", "status": "completed", "output": output,
            "usage": {"input_tokens": 10, "output_tokens": 2},
        }})
    }

    #[test]
    fn finish_mapping_and_truncation() {
        let text =
            |t: &str| json!({"type": "response.output_text.delta", "output_index": 0, "delta": t});
        // Cut by the output limit.
        let r = feed(&[
            text("partial"),
            json!({"type": "response.incomplete", "response": {
                "id": "r", "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"input_tokens": 5, "output_tokens": 9},
            }}),
        ])
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(r.content, [json!({"type": "text", "text": "partial"})]);
        assert_eq!(r.usage.output_tokens, 9);
        let r = feed(&[json!({"type": "response.incomplete", "response": {
            "incomplete_details": {"reason": "content_filter"}}})])
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("refusal"));
        // A refusal part.
        let r = feed(&[
            json!({"type": "response.refusal.delta", "output_index": 0, "delta": "I can't."}),
            completed(json!([])),
        ])
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("refusal"));
        assert_eq!(r.content[0]["text"], "I can't.");

        // Cut before the terminal event: an error (retried by the client).
        let e = feed(&[text("par")]).unwrap_err();
        assert!(matches!(e, LlmError::Stream(_)) && e.is_retryable(), "{e}");

        // A server that streams nothing but the terminal event: its output is the message.
        let r = feed(&[completed(json!([
            {"type": "reasoning", "id": "rs", "summary": [{"type": "summary_text", "text": "Thinking."}],
             "encrypted_content": "enc"},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "Hello."}]},
            {"type": "web_search_call", "id": "ws"},
            {"type": "function_call", "call_id": "c9", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
        ]))])
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(r.content[0]["thinking"], "Thinking.");
        assert_eq!(r.content[0][REASONING_ITEM_KEY]["encrypted_content"], "enc");
        assert_eq!(r.content[1], json!({"type": "text", "text": "Hello."}));
        assert_eq!(
            r.content[2],
            tool_use("c9", "bash", json!({"command": "ls"}))
        );
        assert_eq!(r.content.len(), 3, "a hosted tool call has no block");
        assert_eq!(r.usage.input_tokens, 10);
    }

    #[test]
    fn bad_arguments_are_reported_not_run() {
        let added = json!({"type": "response.output_item.added", "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "bash", "arguments": ""}});
        let done = |args: &str| {
            json!({"type": "response.output_item.done", "output_index": 0,
            "item": {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "bash", "arguments": args}})
        };
        let r = feed(&[
            added.clone(),
            done("{\"command\": \"ls"),
            completed(json!([])),
        ])
        .unwrap();
        assert_eq!(r.content[0]["input"], json!({}));
        assert_eq!(r.invalid_tool_inputs["c1"], "{\"command\": \"ls");
        let r = feed(&[added.clone(), done("[1]"), completed(json!([]))]).unwrap();
        assert_eq!(r.invalid_tool_inputs["c1"], "[1]");
        // A call the output limit cut: its pieces are all there is.
        let r = feed(&[
            added,
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"comm"}),
            json!({"type": "response.incomplete", "response": {
                "incomplete_details": {"reason": "max_output_tokens"}}}),
        ])
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(r.invalid_tool_inputs["c1"], "{\"comm");
        // Empty arguments are an empty object.
        let r = feed(&[completed(json!([
            {"type": "function_call", "call_id": "c2", "name": "list_dir", "arguments": ""}]))])
        .unwrap();
        assert_eq!(r.content[0], tool_use("c2", "list_dir", json!({})));
        // A call without any id gets one that no other response of the session has.
        let anonymous = || {
            feed(&[completed(json!([
                {"type": "function_call", "name": "list_dir", "arguments": ""}]))])
            .unwrap()
            .content[0]["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let (a, b) = (anonymous(), anonymous());
        assert!(a.starts_with("call_"), "{a}");
        assert_ne!(a, b, "synthetic ids repeat across responses");
    }

    #[test]
    fn in_stream_failures_normalize_for_retries() {
        let kind = |e: &LlmError| match e {
            LlmError::StreamApi { kind, .. } => kind.clone(),
            other => panic!("{other}"),
        };
        let e = feed(&[
            json!({"type": "response.created", "response": {"id": "r"}}),
            json!({"type": "response.failed", "response": {"id": "r", "status": "failed",
                "error": {"code": "server_error", "message": "The server had an error."}}}),
        ])
        .unwrap_err();
        assert_eq!(kind(&e), "api_error");
        assert!(e.is_retryable());
        let e = feed(&[json!({"type": "error", "code": "rate_limit_exceeded",
            "message": "Rate limit reached", "param": null, "sequence_number": 3})])
        .unwrap_err();
        assert_eq!(kind(&e), "rate_limit_error");
        assert!(e.is_retryable() && e.to_string().contains("rate_limit_exceeded"));
        let e = feed(&[json!({"type": "error", "error":
            {"type": "invalid_request_error", "code": "context_length_exceeded", "message": "Too long."}})])
        .unwrap_err();
        // The code is kept as the kind: the engine compacts on it instead of rolling back.
        assert_eq!(kind(&e), crate::llm::KIND_CONTEXT);
        assert_eq!(e.class(), crate::llm::ErrorClass::ContextTooLong);
        assert!(e.is_request_rejection() && !e.is_retryable());
        assert!(e.to_string().contains("context_length_exceeded"), "{e}");
        let e = stream_failure(Some("invalid_prompt"), None, "bad");
        assert_eq!(e.class(), crate::llm::ErrorClass::InvalidRequest);
        // An exhausted allowance is not retried.
        for code in ["insufficient_quota", "usage_limit_reached"] {
            let e = stream_failure(Some(code), None, "no more");
            assert_eq!(kind(&e), KIND_NO_CREDITS);
            assert!(!e.is_retryable());
        }
        assert_eq!(kind(&stream_failure(None, None, "boom")), "unknown");
        assert!(stream_failure(Some("server_is_overloaded"), None, "busy").is_retryable());
    }

    #[test]
    fn usage_variants() {
        let u = usage(&json!({"input_tokens": 100, "output_tokens": 7}));
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_input_tokens),
            (100, 7, 0)
        );
        let u = usage(
            &json!({"input_tokens": 100, "output_tokens": 7, "total_tokens": 107,
            "input_tokens_details": {"cached_tokens": 60},
            "output_tokens_details": {"reasoning_tokens": 5}}),
        );
        assert_eq!((u.input_tokens, u.cache_read_input_tokens), (40, 60));
        assert_eq!(
            u.output_tokens, 7,
            "reasoning tokens are part of the output"
        );
        assert_eq!(u.cost_nanousd, None);
    }
}
