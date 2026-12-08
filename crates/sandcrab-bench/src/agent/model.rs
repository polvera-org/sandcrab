//! The fake model: an Anthropic Messages endpoint on loopback that plays a [`Script`].
//!
//! It answers from the request alone (where the script is: see [`position`]), so it stays
//! right across compactions, and it reports the request's own token count as
//! `input_tokens`, so the agent's context accounting (and its compaction) runs on the same
//! numbers the bench reports. Every request is counted and logged.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{Value, json};

use super::http::{Reply, Request, Server};
use super::script::{Script, call_id, marker};
use super::tokens::{self, Counted};

/// How a compaction request starts (`COMPACT_PROMPT` of the agent's `engine::compact`).
const COMPACT_PROMPT_START: &str = "This message is from the agent harness, not from the user.";

/// One tool result the model was sent, as sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResultSize {
    pub id: String,
    pub bytes: u64,
    pub tokens: u64,
}

/// One request the model received.
#[derive(Debug, Clone, Serialize)]
pub struct Logged {
    /// A compaction (summary) request.
    pub summary: bool,
    pub counted: Counted,
    /// Tokens identical to the previous request's start ([`tokens::cached_estimate`]).
    pub cached: u64,
    pub output_tokens: u64,
    /// The tool results that are new in this request (its last message).
    pub new_results: Vec<ResultSize>,
}

#[derive(Debug, Default)]
struct State {
    log: Vec<Logged>,
    first_body: Option<Value>,
    prev_body: Option<Value>,
}

/// A running fake model.
#[derive(Debug, Clone)]
pub struct Model {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Model {
    pub fn start(script: Script) -> std::io::Result<Self> {
        let state: Arc<Mutex<State>> = Arc::default();
        let (st, script) = (state.clone(), Arc::new(script));
        let server = Server::start(move |req| handle(req, &script, &st))?;
        Ok(Self {
            url: server.url,
            state,
        })
    }

    #[must_use]
    pub fn log(&self) -> Vec<Logged> {
        self.state.lock().expect("lock").log.clone()
    }

    /// The first request's body, whole.
    #[must_use]
    pub fn first_body(&self) -> Option<Value> {
        self.state.lock().expect("lock").first_body.clone()
    }
}

fn handle(req: &Request, script: &Script, state: &Mutex<State>) -> Reply {
    if req.method != "POST" || !req.path.starts_with("/v1/messages") {
        return Reply::empty("404 Not Found");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
        return error("the body is not JSON");
    };
    let summary = is_summary_request(&body);
    let blocks = if summary {
        vec![text_block(&summary_text(&body))]
    } else {
        match next_blocks(script, &body) {
            Ok(b) => b,
            Err(e) => return error(&e),
        }
    };
    let counted = Counted::of(&body, req.body.len());
    let output_tokens = blocks.iter().map(tokens::count_json).sum();
    let mut st = state.lock().expect("lock");
    let cached = tokens::cached_estimate(st.prev_body.as_ref(), &body, &counted);
    let input_tokens = counted.total();
    st.log.push(Logged {
        summary,
        counted,
        cached,
        output_tokens,
        new_results: new_results(&body),
    });
    if st.first_body.is_none() {
        st.first_body = Some(body.clone());
    }
    st.prev_body = Some(body.clone());
    drop(st);
    let stop = if blocks.iter().any(|b| b["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    let model = body["model"].as_str().unwrap_or("fake").to_owned();
    Reply::sse(sse(&model, &blocks, stop, input_tokens, output_tokens))
}

fn error(message: &str) -> Reply {
    let body =
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}});
    Reply {
        status: "400 Bad Request",
        ..Reply::json(&body)
    }
}

fn text_block(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn is_summary_request(body: &Value) -> bool {
    body["messages"]
        .as_array()
        .and_then(|m| m.last())
        .is_some_and(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with(COMPACT_PROMPT_START))
        })
}

/// Where the script is: `(turn, next call)`, the furthest point any marker in the request
/// names. A prompt `[task N]` is `(N, 0)`; a call id `toolu_bench_N_K` is `(N, K + 1)`; a
/// summary's `[resume task N call K]` is `(N, K)`.
#[must_use]
pub fn position(body: &Value) -> Option<(usize, usize)> {
    let text = body["messages"].to_string();
    let mut best: Option<(usize, usize)> = None;
    let mut see = |p: (usize, usize)| {
        if best.is_none_or(|b| p > b) {
            best = Some(p);
        }
    };
    for (i, _) in text.match_indices("[task ") {
        if let Some(n) = number_at(&text[i + 6..]) {
            see((n, 0));
        }
    }
    for (i, _) in text.match_indices("toolu_bench_") {
        let rest = &text[i + 12..];
        if let Some(n) = number_at(rest)
            && let Some(k) = rest.split_once('_').and_then(|(_, after)| number_at(after))
        {
            see((n, k + 1));
        }
    }
    for (i, _) in text.match_indices("[resume task ") {
        let rest = &text[i + 13..];
        if let Some(n) = number_at(rest)
            && let Some(k) = rest
                .split_once(" call ")
                .and_then(|(_, after)| number_at(after))
        {
            see((n, k));
        }
    }
    best
}

fn number_at(s: &str) -> Option<usize> {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn next_blocks(script: &Script, body: &Value) -> Result<Vec<Value>, String> {
    let (n, k) = position(body).ok_or("no task marker in the request")?;
    let turn = script
        .turns
        .get(n)
        .ok_or_else(|| format!("the script has no task {n}"))?;
    Ok(match turn.calls.get(k) {
        Some(c) => vec![
            text_block(&format!("Step {} of task {n}: `{}`.", k + 1, c.tool)),
            json!({"type": "tool_use", "id": call_id(n, k), "name": c.tool, "input": c.input}),
        ],
        None => vec![text_block(&turn.answer)],
    })
}

/// A summary of about 2 KB in the sections the agent asks for, ending with the resume
/// marker of the point the conversation stopped at.
fn summary_text(body: &Value) -> String {
    let mut without_prompt = body.clone();
    if let Some(m) = without_prompt["messages"].as_array_mut() {
        m.pop();
    }
    let (n, k) = position(&without_prompt).unwrap_or((0, 0));
    let mut s = format!(
        "1. Task: the user asks a series of questions about the fixture crate, most recently {}.\n\
         2. Decisions: answer each question from the files themselves; no file was changed.\n\
         3. Files: src/mod_*.rs (generated modules of documented functions that scale one field \
         of each item and fail with Error::TooLarge past a limit), src/parser.rs, run_tests.sh.\n\
         4. Commands: wc -l on modules (about 380 lines each); grep for function names.\n\
         5. State: nothing is broken.\n\
         6. Progress:\n   Done so far: every earlier task was answered.\n   Remaining: the current task.\n   \
         Next step: continue the current task.\n\
         7. Instructions in force: none beyond the user's requests.\n",
        marker(n)
    );
    while s.len() < 2000 {
        s.push_str("Every module follows the same pattern of functions and error handling. ");
    }
    s.push_str(&format!("\n[resume task {n} call {k}]"));
    s
}

fn new_results(body: &Value) -> Vec<ResultSize> {
    let Some(last) = body["messages"].as_array().and_then(|m| m.last()) else {
        return Vec::new();
    };
    last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .map(|b| {
            let c = &b["content"];
            let text = match c {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .map(|p| {
                        p["text"]
                            .as_str()
                            .map_or_else(|| p.to_string(), str::to_owned)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => other.to_string(),
            };
            ResultSize {
                id: b["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                bytes: text.len() as u64,
                tokens: tokens::count(&text),
            }
        })
        .collect()
}

fn event(v: &Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap_or(""))
}

/// The streamed answer, in the Anthropic Messages SSE format.
fn sse(model: &str, blocks: &[Value], stop: &str, input_tokens: u64, output_tokens: u64) -> String {
    let mut s = event(&json!({
        "type": "message_start",
        "message": {
            "id": format!("msg_bench_{}", uuid::Uuid::new_v4().simple()),
            "type": "message", "role": "assistant", "model": model, "content": [],
            "usage": {"input_tokens": input_tokens, "output_tokens": 1},
        },
    }));
    for (i, b) in blocks.iter().enumerate() {
        let (start, delta) = if b["type"] == "text" {
            (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": b["text"]}),
            )
        } else {
            (
                json!({"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}),
                json!({"type": "input_json_delta", "partial_json": b["input"].to_string()}),
            )
        };
        s += &event(&json!({"type": "content_block_start", "index": i, "content_block": start}));
        s += &event(&json!({"type": "content_block_delta", "index": i, "delta": delta}));
        s += &event(&json!({"type": "content_block_stop", "index": i}));
    }
    s += &event(&json!({
        "type": "message_delta",
        "delta": {"stop_reason": stop},
        "usage": {"output_tokens": output_tokens},
    }));
    s += &event(&json!({"type": "message_stop"}));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::script;

    fn body(messages: Value) -> Value {
        json!({"model": "m", "system": "s", "tools": [], "messages": messages})
    }

    #[test]
    fn position_follows_prompts_calls_and_summaries() {
        assert_eq!(position(&body(json!([]))), None);
        let prompt = json!({"role": "user", "content": "[task 3] go"});
        assert_eq!(position(&body(json!([prompt]))), Some((3, 0)));
        let used = json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_bench_3_1", "name": "bash", "input": {}}]});
        assert_eq!(position(&body(json!([prompt, used]))), Some((3, 2)));
        // After a compaction: the summary carries older prompts and the resume marker.
        let summary =
            json!({"role": "user", "content": "[task 1] [task 2] ... [resume task 3 call 2]"});
        let note = json!({"role": "user", "content": "<harness_note>continue</harness_note>"});
        assert_eq!(position(&body(json!([summary, note]))), Some((3, 2)));
    }

    #[test]
    fn plays_the_script_then_answers() {
        let s = script::typical();
        let first = next_blocks(
            &s,
            &body(json!([{"role": "user", "content": s.turns[0].prompt}])),
        )
        .unwrap();
        assert_eq!(first[1]["name"], "list_dir");
        assert_eq!(first[1]["id"], "toolu_bench_0_0");
        let done = body(json!([
            {"role": "user", "content": s.turns[0].prompt},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_bench_0_4", "name": "bash", "input": {}}]},
        ]));
        let last = next_blocks(&s, &done).unwrap();
        assert_eq!(last, vec![text_block(&s.turns[0].answer)]);
        assert!(next_blocks(&s, &body(json!([{"role": "user", "content": "[task 9]"}]))).is_err());
    }

    #[test]
    fn recognises_a_summary_request_and_resumes_where_it_was() {
        let b = body(json!([
            {"role": "user", "content": "[task 4] read"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_bench_4_0", "name": "file_read", "input": {}}]},
            {"role": "user", "content": format!("{COMPACT_PROMPT_START} Stop working.")},
        ]));
        assert!(is_summary_request(&b));
        let t = summary_text(&b);
        assert!(t.ends_with("[resume task 4 call 1]"), "{t}");
        assert!(t.len() > 2000);
        assert!(!is_summary_request(&body(
            json!([{"role": "user", "content": "[task 0]"}])
        )));
    }

    #[test]
    fn new_results_are_the_last_message_s() {
        let b = body(json!([
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "old"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b",
                "content": [{"type": "text", "text": "hello world"}]}]},
        ]));
        assert_eq!(
            new_results(&b),
            vec![ResultSize {
                id: "b".into(),
                bytes: 11,
                tokens: 2
            }]
        );
    }

    #[test]
    fn the_stream_carries_the_counted_usage() {
        let s = sse("m", &[text_block("hi")], "end_turn", 1234, 5);
        assert!(s.contains("\"input_tokens\":1234"));
        assert!(s.contains("\"stop_reason\":\"end_turn\""));
        assert!(s.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    }
}
