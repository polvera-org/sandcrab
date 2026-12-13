//! Chat Completions stream chunks → the engine's events and an Anthropic-shaped message.
//!
//! | Chat Completions | Engine (Anthropic shape) |
//! | --- | --- |
//! | `delta.content` | `text` block, [`LlmEvent::TextDelta`] |
//! | `delta.reasoning_content` / `delta.reasoning` | `thinking` block (no signature; `reasoning_field` records the name), [`LlmEvent::ThinkingDelta`] |
//! | `delta.reasoning_details[]` pieces | merged by `index` into the block's `reasoning_details`, kept opaque for the echo |
//! | `delta.tool_calls[i]` (`id`, `function.name`, `function.arguments` pieces) | one `tool_use` block per `index`, `input` parsed when the message finishes |
//! | `finish_reason` `stop` / `tool_calls` / `length` / `content_filter` | `stop_reason` `end_turn` / `tool_use` / `max_tokens` / `refusal` |
//! | `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` / `cache_write_tokens` | `input_tokens` (uncached), `output_tokens`, `cache_read_input_tokens` / `cache_creation_input_tokens` |
//! | `usage.cost` (US dollars) | `cost_nanousd` |
//! | `{"error": {...}}` chunk | [`LlmError::StreamApi`] |

use serde_json::{Map, Value, json};

use crate::llm::sse::{SseFrame, SseParser};
use crate::llm::{EventSink, LlmError, LlmEvent, Response, Usage};

/// The delta fields servers stream reasoning in.
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];
/// SubQ sends its reasoning encrypted, as one token with this prefix: nothing to show or keep.
const OPAQUE_REASONING: &str = "rt1.";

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
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        cost_nanousd: v["cost"]
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0)
            .map(|c| (c * 1e9).round() as u64),
    }
}

/// Merge streamed `reasoning_details` pieces into the block's list: pieces with the same
/// `index` and `type` are one entry whose text fields grow; everything else is kept as sent.
fn merge_details(block: &mut Value, pieces: &[Value]) {
    let Some(obj) = block.as_object_mut() else {
        return;
    };
    let list = obj
        .entry("reasoning_details")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(list) = list else { return };
    for piece in pieces {
        let same = |e: &&mut Value| {
            !piece["index"].is_null() && e["index"] == piece["index"] && e["type"] == piece["type"]
        };
        match (list.iter_mut().find(same), piece.as_object()) {
            (Some(entry), Some(fields)) => {
                for (k, v) in fields {
                    match (entry.get_mut(k), v) {
                        (Some(Value::String(have)), Value::String(more))
                            if matches!(k.as_str(), "text" | "summary" | "data") =>
                        {
                            have.push_str(more);
                        }
                        (_, Value::Null) => {}
                        _ => entry[k] = v.clone(),
                    }
                }
            }
            _ => list.push(piece.clone()),
        }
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
                    .map_or_else(|| crate::llm::synthetic_call_id(block), str::to_owned);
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
            if let Some(t) = delta[field]
                .as_str()
                .filter(|t| !t.is_empty() && !t.starts_with(OPAQUE_REASONING))
            {
                let i = self.open(Open::Thinking, field, sink);
                append(&mut self.resp.content[i], "thinking", t);
                sink.on_event(LlmEvent::ThinkingDelta(t.to_owned()));
                break;
            }
        }
        if let Some(pieces) = delta["reasoning_details"]
            .as_array()
            .filter(|p| !p.is_empty())
        {
            let i = self.open(Open::Thinking, "reasoning", sink);
            merge_details(&mut self.resp.content[i], pieces);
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

    /// The message. A stream that ended without a finish reason was cut: always when there
    /// was no `[DONE]` either, and also with `[DONE]` when it had started a text or a tool
    /// call (a proxy that ends a broken upstream stream cleanly). A tool call that was
    /// named and never finished must not run with the arguments that happened to arrive.
    pub fn finish(mut self, sink: &mut dyn EventSink) -> Result<Response, LlmError> {
        let began = !self.resp.content.is_empty() || !self.tools.is_empty();
        if self.finish.is_none() && (!self.done || began) {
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

    /// Recorded from OpenRouter (see the first lines of each file), sanitized.
    macro_rules! recorded {
        ($path:literal) => {
            include_str!(concat!(
                "../../../tests/fixtures/openai-compatible/openrouter/",
                $path
            ))
        };
    }
    /// Hand-written, for what no recording covers.
    macro_rules! synthetic {
        ($path:literal) => {
            include_str!(concat!(
                "../../../tests/fixtures/openai-compatible/synthetic/",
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

    /// Recorded tool calls of three model families assemble to the same blocks, whatever
    /// the chunking: one call, and two parallel calls.
    #[test]
    fn recorded_tool_calls_assemble_at_any_chunking() {
        let ls = tool_use("call_fixture_1", "bash", json!({"command": "ls /work"}));
        let read = tool_use(
            "call_fixture_2",
            "file_read",
            json!({"path": "/work/README.md"}),
        );
        for (name, body) in [
            ("gpt", recorded!("gpt/tool_call.sse")),
            ("claude", recorded!("claude/tool_call.sse")),
            ("deepseek", recorded!("deepseek/tool_call.sse")),
        ] {
            for chunk in [1, 7, 64, 100_000] {
                let mut rec = Rec::default();
                let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
                assert_eq!(r.stop_reason.as_deref(), Some("tool_use"), "{name}");
                assert_eq!(r.content.last(), Some(&ls), "{name}");
                assert!(r.invalid_tool_inputs.is_empty(), "{name}");
                assert_eq!(rec.1, r.content, "{name}: finished blocks are the message");
                assert_eq!(r.id, "<id>");
            }
        }
        for (name, body, text) in [
            ("gpt", recorded!("gpt/parallel_tool_calls.sse"), None),
            ("claude", recorded!("claude/parallel_tool_calls.sse"), None),
            (
                "deepseek",
                recorded!("deepseek/parallel_tool_calls.sse"),
                Some("I'll call both tools at once.\n\n"),
            ),
        ] {
            for chunk in [1, 7, 64, 100_000] {
                let mut rec = Rec::default();
                let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
                assert_eq!(r.stop_reason.as_deref(), Some("tool_use"), "{name}");
                let mut want = vec![ls.clone(), read.clone()];
                if let Some(t) = text {
                    want.insert(0, json!({"type": "text", "text": t}));
                }
                assert_eq!(r.content, want, "{name}");
                assert_eq!(rec.1, r.content, "{name}");
            }
        }
        // The model named in the stream is the one that served.
        let r = parse_stream(
            recorded!("gpt/tool_call.sse").as_bytes(),
            512,
            &mut NoopSink,
        )
        .unwrap();
        assert_eq!(r.model, "openai/gpt-5.4-nano");
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 83,
                output_tokens: 20,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                cost_nanousd: Some(41_600),
            }
        );
    }

    /// Argument pieces of two calls arriving interleaved (synthetic: no recording has it).
    #[test]
    fn interleaved_tool_calls_assemble() {
        for chunk in [1, 7, 64, 100_000] {
            let mut rec = Rec::default();
            let body = synthetic!("interleaved_tool_calls.sse");
            let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
            assert_eq!(r.id, "chatcmpl-fixture-1");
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
            assert_eq!(r.usage.input_tokens, 200);
            assert_eq!(r.usage.cache_read_input_tokens, 1000);
            assert_eq!(r.usage.cost_nanousd, None);
        }
    }

    /// Recorded usage: automatic caching (OpenAI family), cache writes and reads through
    /// `cache_control` parts (Claude), and the server's own cost.
    #[test]
    fn recorded_usage_reports_cache_writes_reads_and_cost() {
        let usage = |body: &str| {
            parse_stream(body.as_bytes(), 4096, &mut NoopSink)
                .unwrap()
                .usage
        };
        let u = usage(recorded!("claude/cache_first.sse"));
        assert_eq!(
            u,
            Usage {
                input_tokens: 11,
                output_tokens: 4,
                cache_creation_input_tokens: 12_614,
                cache_read_input_tokens: 0,
                cost_nanousd: Some(1_579_850),
            }
        );
        assert_eq!(u.prompt_tokens(), 12_625);
        let u = usage(recorded!("claude/cache_second.sse"));
        assert_eq!(
            (
                u.input_tokens,
                u.cache_creation_input_tokens,
                u.cache_read_input_tokens,
                u.cost_nanousd
            ),
            (11, 0, 12_614, Some(129_240))
        );
        let u = usage(recorded!("gpt/cache_first.sse"));
        assert_eq!((u.input_tokens, u.cache_read_input_tokens), (7021, 0));
        let u = usage(recorded!("gpt/cache_second.sse"));
        assert_eq!(
            (u.input_tokens, u.cache_read_input_tokens, u.cost_nanousd),
            (109, 6912, Some(166_290))
        );
    }

    /// Recorded reasoning: `delta.reasoning` for display, `delta.reasoning_details` merged
    /// into one opaque entry (the signature arrives in a piece of its own).
    #[test]
    fn recorded_reasoning_is_shown_and_kept_whole() {
        let thought = "I'm comparing 9.9 and 9.11 by treating 9.9 as 9.90, which is clearly \
                       bigger than 9.11. So the answer is 9.9, and I'll keep it to one word.\n\n";
        for chunk in [3, 100_000] {
            let mut rec = Rec::default();
            let body = recorded!("claude/reasoning.sse");
            let r = parse_stream(body.as_bytes(), chunk, &mut rec).unwrap();
            assert_eq!(
                r.content,
                [
                    json!({
                        "type": "thinking",
                        "thinking": thought,
                        "reasoning_field": "reasoning",
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": thought,
                            "format": "anthropic-claude-v1",
                            "index": 0,
                            "signature": "c2lnbmF0dXJlLWZpeHR1cmU=",
                        }],
                    }),
                    json!({
                        "type": "text",
                        "text": "Comparing 9.90 and 9.11 digit by digit, 9.9 is larger.\n\n**9.9**",
                    }),
                ]
            );
            assert_eq!(r.stop_reason.as_deref(), Some("end_turn"));
            let shown: String = rec
                .0
                .iter()
                .filter_map(|e| e.strip_prefix("think:"))
                .collect();
            assert_eq!(shown, thought);
            assert_eq!(rec.1, r.content);
        }

        // A reasoning model that calls a tool: thinking, then the call.
        let r = parse_stream(
            recorded!("deepseek/tool_call.sse").as_bytes(),
            50,
            &mut NoopSink,
        )
        .unwrap();
        let kinds: Vec<&str> = r
            .content
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["thinking", "tool_use"]);
        let thought = "The user wants me to run ls /work with bash tool. Let me do that.";
        assert_eq!(r.content[0]["thinking"], thought);
        assert_eq!(
            r.content[0]["reasoning_details"],
            json!([{"type": "reasoning.text", "text": thought, "format": "unknown", "index": 0}])
        );

        // Cut by the token limit while still reasoning: no text, `max_tokens`.
        let r = parse_stream(
            recorded!("deepseek/cache_first.sse").as_bytes(),
            50,
            &mut NoopSink,
        )
        .unwrap();
        assert_eq!(r.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(r.content.len(), 1);
        assert_eq!(r.content[0]["type"], "thinking");
    }

    /// SubQ's encrypted `reasoning` is neither shown nor kept.
    #[test]
    fn opaque_reasoning_is_dropped() {
        let mut acc = ChatAccumulator::default();
        let mut sink = Rec::default();
        let chunk =
            json!({"choices": [{"delta": {"reasoning": "rt1.0.c2VjcmV0", "content": "391"}}]});
        acc.apply(&chunk, &mut sink).unwrap();
        assert_eq!(acc.resp.content, [json!({"type": "text", "text": "391"})]);
        assert!(
            !sink.0.iter().any(|e| e.starts_with("think:")),
            "{:?}",
            sink.0
        );
    }

    /// `reasoning_content` (synthetic: OpenRouter sends `reasoning`).
    #[test]
    fn reasoning_content_is_a_thinking_block_too() {
        let mut rec = Rec::default();
        let body = synthetic!("reasoning_content.sse");
        let r = parse_stream(body.as_bytes(), 13, &mut rec).unwrap();
        assert_eq!(
            r.content[0],
            json!({"type": "thinking", "thinking": "The user wants a greeting. Keep it short.",
                   "reasoning_field": "reasoning_content"})
        );
        assert_eq!(r.content[1], json!({"type": "text", "text": "Hello!"}));
        assert!(rec.0.contains(&"start:0:thinking".to_owned()));
        assert_eq!(r.usage.output_tokens, 21);
    }

    #[test]
    fn reasoning_details_merge_by_index_and_type() {
        let mut block = json!({"type": "thinking", "thinking": ""});
        merge_details(
            &mut block,
            &[json!({"type": "reasoning.text", "text": "a", "index": 0, "signature": null})],
        );
        merge_details(
            &mut block,
            &[
                json!({"type": "reasoning.text", "text": "b", "index": 0}),
                json!({"type": "reasoning.encrypted", "data": "QUJD", "index": 1, "id": "r1"}),
            ],
        );
        merge_details(
            &mut block,
            &[
                json!({"type": "reasoning.text", "signature": "sig", "index": 0}),
                json!({"type": "reasoning.encrypted", "data": "REVG", "index": 1}),
                json!({"type": "reasoning.summary", "summary": "no index"}),
                json!({"type": "reasoning.summary", "summary": "kept apart"}),
            ],
        );
        assert_eq!(
            block["reasoning_details"],
            json!([
                {"type": "reasoning.text", "text": "ab", "index": 0, "signature": "sig"},
                {"type": "reasoning.encrypted", "data": "QUJDREVG", "index": 1, "id": "r1"},
                {"type": "reasoning.summary", "summary": "no index"},
                {"type": "reasoning.summary", "summary": "kept apart"},
            ])
        );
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
        // A missing id is filled in, and never with one an earlier response already used:
        // the history, the tool-call updates and the permission gate are keyed by it.
        let id = |r: &Response| r.content[0]["id"].as_str().unwrap().to_owned();
        let again = feed(&[delta(call.clone(), Some("stop"))]).unwrap();
        assert!(
            id(&r).starts_with("call_") && id(&r).ends_with("_0"),
            "{}",
            id(&r)
        );
        assert_ne!(id(&r), id(&again), "synthetic ids repeat across responses");
        let two = json!({"tool_calls": [
            {"index": 0, "function": {"name": "bash", "arguments": "{}"}},
            {"index": 1, "function": {"name": "bash", "arguments": "{}"}}]});
        let r2 = feed(&[delta(two, Some("tool_calls"))]).unwrap();
        assert_ne!(r2.content[0]["id"], r2.content[1]["id"]);

        // Cut before any finish reason: an error (retried by the client).
        let e = feed(&[delta(json!({"content": "par"}), None)]).unwrap_err();
        assert!(matches!(e, LlmError::Stream(_)) && e.is_retryable(), "{e}");

        // `[DONE]` without a finish reason, after a tool call was started: cut as well.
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
        let e = acc.finish(&mut NoopSink).unwrap_err();
        assert!(matches!(e, LlmError::Stream(_)) && e.is_retryable(), "{e}");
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
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_input_tokens,
                u.cost_nanousd
            ),
            (100, 7, 0, None)
        );
        let u = usage(
            &json!({"prompt_tokens": 100, "completion_tokens": 7, "prompt_cache_hit_tokens": 60}),
        );
        assert_eq!((u.input_tokens, u.cache_read_input_tokens), (40, 60));
        let u = usage(
            &json!({"prompt_tokens": 100, "completion_tokens": 7, "cost": 0.0000416,
            "prompt_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 30}}),
        );
        assert_eq!(
            (
                u.input_tokens,
                u.cache_creation_input_tokens,
                u.cache_read_input_tokens
            ),
            (20, 30, 50)
        );
        assert_eq!(u.prompt_tokens(), 100);
        assert_eq!(u.cost_nanousd, Some(41_600));
        assert_eq!(usage(&json!({"cost": -1.0})).cost_nanousd, None);
    }
}
