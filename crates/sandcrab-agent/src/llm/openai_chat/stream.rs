//! Chat Completions stream chunks → the engine's events and an Anthropic-shaped message.
//!
//! | Chat Completions | Engine (Anthropic shape) |
//! | --- | --- |
//! | `delta.content` | `text` block, [`LlmEvent::TextDelta`] |
//! | `delta.reasoning_content` / `delta.reasoning` | `thinking` block (no signature; `reasoning_field` records the name), [`LlmEvent::ThinkingDelta`] |
//! | `delta.tool_calls[i]` (`id`, `function.name`, `function.arguments` pieces) | one `tool_use` block per `index`, `input` parsed when the message finishes |
//! | `finish_reason` `stop` / `tool_calls` / `length` / `content_filter` | `stop_reason` `end_turn` / `tool_use` / `max_tokens` / `refusal` |
//! | `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` | `input_tokens` (uncached), `output_tokens`, `cache_read_input_tokens` |
//! | `{"error": {...}}` chunk | [`LlmError::StreamApi`] |

use serde_json::{Map, Value, json};

use crate::llm::sse::{SseFrame, SseParser};
use crate::llm::{EventSink, LlmError, LlmEvent, Response, Usage};

/// The delta fields servers stream reasoning in.
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];

/// Chat Completions `usage` → [`Usage`]. Cached tokens are part of `prompt_tokens` there
/// and separate here.
#[must_use]
pub fn usage(v: &Value) -> Usage {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let details = &v["prompt_tokens_details"];
    let cached = details["cached_tokens"]
        .as_u64()
        .or_else(|| v["prompt_cache_hit_tokens"].as_u64())
        .or_else(|| v["cache_read_input_tokens"].as_u64())
        .unwrap_or(0);
    let written = details["cache_write_tokens"]
        .as_u64()
        .or_else(|| v["cache_creation_input_tokens"].as_u64())
        .unwrap_or(0);
    let prompt = n(&v["prompt_tokens"]);
    Usage {
        input_tokens: prompt.saturating_sub(cached).saturating_sub(written),
        output_tokens: n(&v["completion_tokens"]),
        cache_creation_input_tokens: written,
        cache_read_input_tokens: cached,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    Thinking,
    Text,
}

#[derive(Debug)]
struct ToolSlot {
    /// `tool_calls[].index` on the wire.
    call: u64,
    /// Index in [`Response::content`].
    block: usize,
    args: String,
}

/// Builds a [`Response`] from stream chunks.
#[derive(Debug, Default)]
pub struct ChatAccumulator {
    resp: Response,
    started: bool,
    open: Option<(usize, Open)>,
    tools: Vec<ToolSlot>,
    tools_closed: bool,
    finish: Option<String>,
    done: bool,
}

fn append(block: &mut Value, key: &str, s: &str) {
    if let Some(Value::String(t)) = block.get_mut(key) {
        t.push_str(s);
    }
}

impl ChatAccumulator {
    fn close_open(&mut self, sink: &mut dyn EventSink) {
        if let Some((index, _)) = self.open.take() {
            sink.on_event(LlmEvent::BlockStop {
                index,
                block: self.resp.content[index].clone(),
                invalid_input: None,
            });
        }
    }

    fn open(&mut self, kind: Open, field: &str, sink: &mut dyn EventSink) -> usize {
        if let Some((i, k)) = self.open
            && k == kind
        {
            return i;
        }
        self.close_open(sink);
        let index = self.resp.content.len();
        let (block, name) = match kind {
            Open::Text => (json!({"type": "text", "text": ""}), "text"),
            Open::Thinking => (
                json!({"type": "thinking", "thinking": "", "reasoning_field": field}),
                "thinking",
            ),
        };
        self.resp.content.push(block);
        self.open = Some((index, kind));
        sink.on_event(LlmEvent::BlockStart {
            index,
            kind: name.into(),
        });
        index
    }

    fn tool_delta(&mut self, pos: usize, tc: &Value, sink: &mut dyn EventSink) {
        let call = tc["index"].as_u64().unwrap_or(pos as u64);
        let f = &tc["function"];
        let slot = match self.tools.iter().position(|t| t.call == call) {
            Some(s) => s,
            None => {
                self.close_open(sink);
                let block = self.resp.content.len();
                // Some servers leave the id out: the engine needs one to pair the result.
                let id = tc["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| format!("call_{block}"), str::to_owned);
                self.resp.content.push(json!({
                    "type": "tool_use",
                    "id": id,
                    "name": f["name"].as_str().unwrap_or_default(),
                    "input": {},
                }));
                self.tools.push(ToolSlot {
                    call,
                    block,
                    args: String::new(),
                });
                sink.on_event(LlmEvent::BlockStart {
                    index: block,
                    kind: "tool_use".into(),
                });
                self.tools.len() - 1
            }
        };
        let block = &mut self.resp.content[self.tools[slot].block];
        if block["name"].as_str().is_some_and(str::is_empty)
            && let Some(n) = f["name"].as_str()
        {
            block["name"] = n.into();
        }
        match &f["arguments"] {
            Value::String(s) => self.tools[slot].args.push_str(s),
            // Not the standard, but seen: the whole arguments as an object.
            v @ Value::Object(_) => self.tools[slot].args = v.to_string(),
            _ => {}
        }
    }

    /// Parse every tool call's arguments and report the blocks as finished.
    fn close_tools(&mut self, sink: &mut dyn EventSink) {
        if std::mem::replace(&mut self.tools_closed, true) {
            return;
        }
        for t in &self.tools {
            let parsed = if t.args.trim().is_empty() {
                Some(Value::Object(Map::new()))
            } else {
                serde_json::from_str::<Value>(&t.args)
                    .ok()
                    .filter(Value::is_object)
            };
            let block = &mut self.resp.content[t.block];
            let invalid_input = match parsed {
                Some(v) => {
                    block["input"] = v;
                    None
                }
                None => {
                    let id = block["id"].as_str().unwrap_or_default().to_owned();
                    self.resp.invalid_tool_inputs.insert(id, t.args.clone());
                    Some(t.args.clone())
                }
            };
            sink.on_event(LlmEvent::BlockStop {
                index: t.block,
                block: block.clone(),
                invalid_input,
            });
        }
    }

    /// Apply one decoded chunk.
    pub fn apply(&mut self, chunk: &Value, sink: &mut dyn EventSink) -> Result<(), LlmError> {
        if !chunk["error"].is_null() {
            return Err(super::stream_error(chunk));
        }
        if !std::mem::replace(&mut self.started, true) {
            sink.on_event(LlmEvent::Started);
        }
        if self.resp.id.is_empty()
            && let Some(id) = chunk["id"].as_str()
        {
            self.resp.id = id.to_owned();
        }
        if self.resp.model.is_empty()
            && let Some(m) = chunk["model"].as_str()
        {
            self.resp.model = m.to_owned();
        }
        if chunk["usage"].is_object() {
            self.resp.usage = usage(&chunk["usage"]);
        }
        // One choice is asked for (`n` is never sent); others are ignored.
        let Some(choice) = chunk["choices"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["index"].as_u64().unwrap_or(0) == 0))
        else {
            return Ok(());
        };
        if self.tools_closed {
            return Ok(()); // nothing after the finish reason changes the message
        }
        let delta = &choice["delta"];
        for field in REASONING_FIELDS {
            if let Some(t) = delta[field].as_str().filter(|t| !t.is_empty()) {
                let i = self.open(Open::Thinking, field, sink);
                append(&mut self.resp.content[i], "thinking", t);
                sink.on_event(LlmEvent::ThinkingDelta(t.to_owned()));
                break;
            }
        }
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            let i = self.open(Open::Text, "", sink);
            append(&mut self.resp.content[i], "text", t);
            sink.on_event(LlmEvent::TextDelta(t.to_owned()));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (pos, tc) in calls.iter().enumerate() {
                self.tool_delta(pos, tc, sink);
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_owned());
            self.close_open(sink);
            self.close_tools(sink);
        }
        Ok(())
    }

    /// Decode and apply one SSE frame (`[DONE]` ends the stream).
    pub fn apply_frame(&mut self, f: &SseFrame, sink: &mut dyn EventSink) -> Result<(), LlmError> {
        let data = f.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("bad chunk JSON: {e}")))?;
        self.apply(&v, sink)
    }

    /// `[DONE]` was received.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// The message. A stream that ended with neither a finish reason nor `[DONE]` was cut.
    pub fn finish(mut self, sink: &mut dyn EventSink) -> Result<Response, LlmError> {
        if self.finish.is_none() && !self.done {
            return Err(LlmError::Stream(
                "stream ended before a finish_reason".into(),
            ));
        }
        self.close_open(sink);
        self.close_tools(sink);
        let stop = match self.finish.as_deref() {
            Some("length") => "max_tokens",
            Some("content_filter") => "refusal",
            // Some servers say `stop` for a message that calls tools.
            _ if !self.tools.is_empty() => "tool_use",
            _ => "end_turn",
        };
        self.resp.stop_reason = Some(stop.to_owned());
        Ok(self.resp)
    }
}

/// Parse a whole recorded stream body (tests, fixtures).
pub fn parse_stream(
    body: &[u8],
    chunk: usize,
    sink: &mut dyn EventSink,
) -> Result<Response, LlmError> {
    let mut p = SseParser::default();
    let mut acc = ChatAccumulator::default();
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

    const PARALLEL: &str =
        include_str!("../../../tests/fixtures/openai-compatible/parallel_tool_calls.sse");
    const REASONING: &str =
        include_str!("../../../tests/fixtures/openai-compatible/reasoning_content.sse");
    const REASONING_ALT: &str =
        include_str!("../../../tests/fixtures/openai-compatible/reasoning_field.sse");

    #[derive(Default)]
    struct Rec(Vec<String>, Vec<Value>);
    impl EventSink for Rec {
        fn on_event(&mut self, ev: LlmEvent) {
            match ev {
                LlmEvent::Started => self.0.push("started".into()),
                LlmEvent::TextDelta(t) => self.0.push(format!("text:{t}")),
                LlmEvent::ThinkingDelta(t) => self.0.push(format!("think:{t}")),
                LlmEvent::BlockStart { index, kind } => {
                    self.0.push(format!("start:{index}:{kind}"))
                }
                LlmEvent::BlockStop { index, block, .. } => {
                    self.0.push(format!("stop:{index}"));
                    self.1.push(block);
                }
                _ => {}
            }
        }
    }

    /// Two parallel calls whose argument pieces are split mid-token, at every chunk size.
    #[test]
    fn parallel_tool_calls_assemble_at_any_chunking() {
        for chunk in [1, 7, 64, 100_000] {
            let mut rec = Rec::default();
            let r = parse_stream(PARALLEL.as_bytes(), chunk, &mut rec).unwrap();
            assert_eq!(r.id, "chatcmpl-fixture-1");
            assert_eq!(r.model, "example-model");
            assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
            assert_eq!(r.content.len(), 3, "{:?}", r.content);
            assert_eq!(
                r.content[0],
                json!({"type": "text", "text": "I'll check both."})
            );
            assert_eq!(
                r.content[1],
                json!({"type": "tool_use", "id": "call_a1", "name": "bash",
                       "input": {"command": "ls -la /work", "timeout_ms": 5000}})
            );
            assert_eq!(
                r.content[2],
                json!({"type": "tool_use", "id": "call_b2", "name": "file_read",
                       "input": {"path": "/work/README.md"}})
            );
            assert!(r.invalid_tool_inputs.is_empty());
            // Finished blocks are the message's blocks, in order.
            assert_eq!(rec.1, r.content);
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
            // prompt 1200 of which 1000 cached.
            assert_eq!(
                r.usage,
                Usage {
                    input_tokens: 200,
                    output_tokens: 45,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 1000,
                }
            );
        }
    }

    #[test]
    fn reasoning_becomes_a_thinking_block_under_either_name() {
        for (body, field) in [
            (REASONING, "reasoning_content"),
            (REASONING_ALT, "reasoning"),
        ] {
            let mut rec = Rec::default();
            let r = parse_stream(body.as_bytes(), 13, &mut rec).unwrap();
            assert_eq!(
                r.content[0],
                json!({"type": "thinking", "thinking": "The user wants a greeting. Keep it short.",
                       "reasoning_field": field}),
                "{field}"
            );
            assert_eq!(r.content[1], json!({"type": "text", "text": "Hello!"}));
            assert_eq!(r.stop_reason.as_deref(), Some("end_turn"));
            let thought: String = rec
                .0
                .iter()
                .filter_map(|e| e.strip_prefix("think:"))
                .collect();
            assert_eq!(thought, "The user wants a greeting. Keep it short.");
            assert!(rec.0.contains(&"start:0:thinking".to_owned()));
            assert_eq!(r.usage.output_tokens, 21);
        }
    }

    fn feed(chunks: &[Value]) -> Result<Response, LlmError> {
        let mut acc = ChatAccumulator::default();
        for c in chunks {
            acc.apply(c, &mut NoopSink)?;
        }
        acc.finish(&mut NoopSink)
    }

    fn delta(d: Value, finish: Option<&str>) -> Value {
        json!({"id": "x", "model": "m", "choices": [{"index": 0, "delta": d, "finish_reason": finish}]})
    }

    #[test]
    fn finish_reasons_and_truncation() {
        let r = feed(&[delta(json!({"content": "partial"}), Some("length"))]).unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("max_tokens"));
        let r = feed(&[delta(json!({"content": ""}), Some("content_filter"))]).unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("refusal"));
        assert!(r.content.is_empty(), "empty deltas open no block");
        // `stop` with tool calls still means: run the tools.
        let call =
            json!({"tool_calls": [{"index": 0, "function": {"name": "bash", "arguments": "{}"}}]});
        let r = feed(&[delta(call.clone(), Some("stop"))]).unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(r.content[0]["id"], "call_0", "a missing id is filled in");

        // Cut before any finish reason: an error (retried by the client).
        let e = feed(&[delta(json!({"content": "par"}), None)]).unwrap_err();
        assert!(matches!(e, LlmError::Stream(_)) && e.is_retryable(), "{e}");

        // `[DONE]` without a finish reason is accepted.
        let mut acc = ChatAccumulator::default();
        acc.apply(&delta(call, None), &mut NoopSink).unwrap();
        acc.apply_frame(
            &SseFrame {
                event: None,
                data: "[DONE]".into(),
            },
            &mut NoopSink,
        )
        .unwrap();
        assert!(acc.is_done());
        assert_eq!(
            acc.finish(&mut NoopSink).unwrap().stop_reason.as_deref(),
            Some("tool_use")
        );
    }

    #[test]
    fn bad_arguments_are_reported_not_run() {
        let call = |args: &str| json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "bash", "arguments": args}}]});
        let r = feed(&[
            delta(call("{\"command\": \"ls"), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .unwrap();
        assert_eq!(r.content[0]["input"], json!({}));
        assert_eq!(r.invalid_tool_inputs["c1"], "{\"command\": \"ls");
        let r = feed(&[delta(call("[1]"), Some("tool_calls"))]).unwrap();
        assert_eq!(r.invalid_tool_inputs["c1"], "[1]");
        // Arguments sent whole, as an object.
        let whole = json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "bash", "arguments": {"command": "ls"}}}]});
        let r = feed(&[delta(whole, Some("tool_calls"))]).unwrap();
        assert_eq!(r.content[0]["input"], json!({"command": "ls"}));
        assert!(r.invalid_tool_inputs.is_empty());
    }

    #[test]
    fn in_stream_errors_and_usage_variants() {
        let e = feed(&[
            delta(json!({"content": "Hi"}), None),
            json!({"error": {"message": "Upstream overloaded", "type": "overloaded_error", "code": 529}}),
        ])
        .unwrap_err();
        assert!(
            matches!(&e, LlmError::StreamApi { kind, message } if kind == "overloaded_error" && message == "Upstream overloaded"),
            "{e}"
        );
        assert!(e.is_retryable());

        let u = usage(&json!({"prompt_tokens": 100, "completion_tokens": 7}));
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_input_tokens),
            (100, 7, 0)
        );
        let u = usage(
            &json!({"prompt_tokens": 100, "completion_tokens": 7, "prompt_cache_hit_tokens": 60}),
        );
        assert_eq!((u.input_tokens, u.cache_read_input_tokens), (40, 60));
        let u = usage(&json!({"prompt_tokens": 100, "completion_tokens": 7,
            "prompt_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 30}}));
        assert_eq!(
            (
                u.input_tokens,
                u.cache_creation_input_tokens,
                u.cache_read_input_tokens
            ),
            (20, 30, 50)
        );
        assert_eq!(u.prompt_tokens(), 100);
    }
}
