//! Scripted fake LLM for tests: replays canned responses, records every request.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use super::{EventSink, LlmClient, LlmError, LlmEvent, LlmStream, Request, Response, Usage};

/// Replays `responses` (or errors) in order; fails once the script is exhausted.
#[derive(Debug, Default)]
pub struct ScriptedLlm {
    script: Mutex<VecDeque<Result<Response, LlmError>>>,
    /// `messages` of every request received, in order.
    pub requests: Mutex<Vec<Vec<Value>>>,
    /// `system` of every request received, in order.
    pub systems: Mutex<Vec<String>>,
    pub request_tools: Mutex<Vec<Vec<Value>>>,
    /// Wait this long before the first byte of every response (a stand-in for model latency).
    delay: Duration,
}

impl ScriptedLlm {
    #[must_use]
    pub fn new(responses: Vec<Response>) -> Self {
        Self::with_results(responses.into_iter().map(Ok).collect())
    }

    /// A script that may also fail requests (e.g. an HTTP 400).
    #[must_use]
    pub fn with_results(results: Vec<Result<Response, LlmError>>) -> Self {
        Self {
            script: Mutex::new(results.into()),
            requests: Mutex::new(Vec::new()),
            systems: Mutex::new(Vec::new()),
            request_tools: Mutex::default(),
            delay: Duration::ZERO,
        }
    }

    /// Answer every request only after `delay`.
    #[must_use]
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    #[must_use]
    pub fn requests(&self) -> Vec<Vec<Value>> {
        self.requests.lock().expect("lock").clone()
    }

    /// The system prompt of every request, in order.
    #[must_use]
    pub fn systems(&self) -> Vec<String> {
        self.systems.lock().expect("lock").clone()
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.script.lock().expect("lock").len()
    }
}

/// A `text` block.
#[must_use]
pub fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

/// A `tool_use` block.
#[must_use]
pub fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

/// An HTTP 400 `invalid_request_error` with `message`.
#[must_use]
pub fn bad_request(message: &str) -> LlmError {
    LlmError::Api {
        status: 400,
        kind: "invalid_request_error".into(),
        message: message.into(),
        retry_after: None,
    }
}

/// A canned response with fixed token usage (100 in / 20 out).
#[must_use]
pub fn reply(content: Vec<Value>, stop_reason: &str) -> Response {
    Response {
        id: format!("msg_fake_{}", uuid::Uuid::new_v4().simple()),
        model: "fake-model".into(),
        content,
        stop_reason: Some(stop_reason.into()),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Usage::default()
        },
        ..Response::default()
    }
}

impl LlmClient for ScriptedLlm {
    fn model(&self) -> &str {
        "fake-model"
    }

    fn send(&self, req: &Request<'_>) -> LlmStream {
        self.requests
            .lock()
            .expect("lock")
            .push(req.messages.to_vec());
        self.systems
            .lock()
            .expect("lock")
            .push(req.system.to_owned());
        self.request_tools
            .lock()
            .expect("lock")
            .push(req.tools.to_vec());
        let next = self.script.lock().expect("lock").pop_front();
        let delay = self.delay;
        LlmStream::spawn(move |mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let resp =
                next.ok_or_else(|| LlmError::Stream("fake LLM script exhausted".into()))??;
            tx.on_event(LlmEvent::FirstByte);
            tx.on_event(LlmEvent::Started);
            for (index, b) in resp.content.iter().enumerate() {
                let kind = b["type"].as_str().unwrap_or("").to_owned();
                tx.on_event(LlmEvent::BlockStart {
                    index,
                    kind: kind.clone(),
                });
                match kind.as_str() {
                    "text" => tx.on_event(LlmEvent::TextDelta(
                        b["text"].as_str().unwrap_or("").to_owned(),
                    )),
                    "thinking" => tx.on_event(LlmEvent::ThinkingDelta(
                        b["thinking"].as_str().unwrap_or("").to_owned(),
                    )),
                    _ => {}
                }
                let invalid_input = b["id"]
                    .as_str()
                    .and_then(|id| resp.invalid_tool_inputs.get(id))
                    .cloned();
                tx.on_event(LlmEvent::BlockStop {
                    index,
                    block: b.clone(),
                    invalid_input,
                });
            }
            Ok(resp)
        })
    }
}
