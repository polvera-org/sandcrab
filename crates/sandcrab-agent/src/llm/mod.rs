//! LLM client abstraction. [`anthropic::AnthropicClient`] talks to the Anthropic Messages
//! API (streaming); [`openai_chat::OpenAiChatClient`] talks to any OpenAI-compatible Chat
//! Completions server and [`openai_responses::OpenAiResponsesClient`] to the OpenAI
//! Responses API, each translating at its boundary; [`fake::ScriptedLlm`] replays a script
//! for tests. [`provider`] picks one and holds the credential; [`retry`] is the retry
//! policy they share.

pub mod anthropic;
pub mod codex_auth;
pub mod fake;
pub mod openai_chat;
pub mod openai_responses;
pub mod provider;
pub mod retry;
pub mod sse;

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

/// Token usage of one response (or a running total).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    /// What the server says the response cost, in billionths of a US dollar, when it says
    /// so (OpenRouter's `usage.cost`). Preferred over the price table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nanousd: Option<u64>,
}

impl Usage {
    pub fn add(&mut self, o: &Self) {
        self.input_tokens += o.input_tokens;
        self.output_tokens += o.output_tokens;
        self.cache_creation_input_tokens += o.cache_creation_input_tokens;
        self.cache_read_input_tokens += o.cache_read_input_tokens;
        if self.cost_nanousd.is_some() || o.cost_nanousd.is_some() {
            self.cost_nanousd = Some(self.cost_nanousd.unwrap_or(0) + o.cost_nanousd.unwrap_or(0));
        }
    }

    /// Overwrite the fields present (and numeric) in an API `usage` object. Streaming
    /// `message_delta` usage is cumulative, so overwriting is correct.
    pub fn merge_json(&mut self, v: &Value) {
        let set = |field: &mut u64, key: &str| {
            if let Some(n) = v.get(key).and_then(Value::as_u64) {
                *field = n;
            }
        };
        set(&mut self.input_tokens, "input_tokens");
        set(&mut self.output_tokens, "output_tokens");
        set(
            &mut self.cache_creation_input_tokens,
            "cache_creation_input_tokens",
        );
        set(&mut self.cache_read_input_tokens, "cache_read_input_tokens");
    }

    /// All prompt tokens (uncached + cache writes + cache reads).
    #[must_use]
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_creation_input_tokens + self.cache_read_input_tokens
    }
}

/// One Messages API request. `tools` are already in Anthropic shape; `messages` is the
/// full (append-only) conversation.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub system: &'a str,
    pub tools: &'a [Value],
    pub messages: &'a [Value],
}

/// A complete assistant message.
#[derive(Debug, Clone, Default)]
pub struct Response {
    pub id: String,
    pub model: String,
    /// Content blocks exactly as produced (thinking blocks keep their signatures).
    pub content: Vec<Value>,
    pub stop_reason: Option<String>,
    pub stop_details: Option<Value>,
    pub usage: Usage,
    /// `tool_use` id → raw streamed input that was not a JSON object. The block's `input`
    /// is `{}`; the harness must answer it with an error instead of running the tool.
    pub invalid_tool_inputs: HashMap<String, String>,
}

/// One event of a streamed response, in the order the provider produced it.
///
/// Provider-neutral: nothing here is specific to one API. A stream is zero or more progress
/// events and then exactly one [`LlmEvent::Done`], or an error.
#[derive(Debug, Clone)]
pub enum LlmEvent {
    /// The request is encoded and its bytes are about to be written (once per attempt).
    RequestSent,
    /// The first response byte of this attempt arrived.
    FirstByte,
    /// The provider's first event was decoded: the response has begun. Content may follow
    /// much later; the time from [`LlmEvent::FirstByte`] to here is the client's own.
    Started,
    BlockStart {
        index: usize,
        kind: String,
    },
    TextDelta(String),
    /// Progress-update / summarized thinking text.
    ThinkingDelta(String),
    /// A content block is complete. `block` is the finished block exactly as it will appear
    /// in [`Response::content`] (a `tool_use` block has its parsed `input`).
    BlockStop {
        index: usize,
        block: Value,
        /// A `tool_use` block whose streamed input was not a JSON object: the raw text. The
        /// tool must not be run (see [`Response::invalid_tool_inputs`]).
        invalid_input: Option<String>,
    },
    /// The attempt failed and the request is sent again after `wait`. Everything received
    /// for this request so far is void: a consumer that kept partial output must discard it.
    Retry {
        attempt: u32,
        wait: Duration,
        reason: String,
    },
    /// The complete message. Always the last event.
    Done(Box<Response>),
}

/// Where a provider pushes the events of one response.
pub trait EventSink: Send {
    fn on_event(&mut self, ev: LlmEvent);
}

/// Discards events.
#[derive(Debug, Default)]
pub struct NoopSink;

impl EventSink for NoopSink {
    fn on_event(&mut self, _ev: LlmEvent) {}
}

/// The sending half of an [`LlmStream`], handed to the task that produces the response.
#[derive(Debug, Clone)]
pub struct LlmSender {
    tx: mpsc::UnboundedSender<Result<LlmEvent, LlmError>>,
}

impl EventSink for LlmSender {
    fn on_event(&mut self, ev: LlmEvent) {
        // The receiver is gone when the consumer cancelled: nothing to do.
        let _ = self.tx.send(Ok(ev));
    }
}

/// The events of one response. Dropping it cancels the request.
#[derive(Debug)]
pub struct LlmStream {
    rx: mpsc::UnboundedReceiver<Result<LlmEvent, LlmError>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl LlmStream {
    /// Run `produce` on its own task: it pushes progress into the sender and returns the
    /// complete message, which becomes the final [`LlmEvent::Done`] (or the stream's error).
    /// Must be called inside a Tokio runtime.
    pub fn spawn<F, Fut>(produce: F) -> Self
    where
        F: FnOnce(LlmSender) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Response, LlmError>> + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let res = produce(LlmSender { tx: tx.clone() }).await;
            let _ = tx.send(res.map(|r| LlmEvent::Done(Box::new(r))));
        });
        Self {
            rx,
            task: Some(task),
        }
    }

    /// A stream that fails at once (the request could not even be built).
    #[must_use]
    pub fn failed(e: LlmError) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(Err(e));
        Self { rx, task: None }
    }

    /// The next event; `None` once the stream is over.
    pub async fn next(&mut self) -> Option<Result<LlmEvent, LlmError>> {
        self.rx.recv().await
    }

    /// Drain the stream: progress goes to `sink`, the complete message is returned.
    pub async fn collect(mut self, sink: &mut dyn EventSink) -> Result<Response, LlmError> {
        while let Some(ev) = self.next().await {
            match ev? {
                LlmEvent::Done(r) => return Ok(*r),
                ev => sink.on_event(ev),
            }
        }
        Err(LlmError::Stream(
            "the model stream ended without a result".into(),
        ))
    }
}

impl Drop for LlmStream {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("API error (HTTP {status}, {kind}): {message}")]
    Api {
        status: u16,
        kind: String,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("API stream error ({kind}): {message}")]
    StreamApi { kind: String, message: String },
    #[error("network error: {0}")]
    Transport(String),
    #[error("malformed response stream: {0}")]
    Stream(String),
    #[error("{0}")]
    Config(String),
}

impl LlmError {
    /// 408/409/429/5xx/529, network errors, broken streams and in-stream overloads.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            // An account without credits answers 429 on some servers: waiting does not help.
            Self::Api { status, kind, .. } => {
                kind != openai_chat::KIND_NO_CREDITS
                    && (matches!(status, 408 | 409 | 429) || *status >= 500)
            }
            Self::StreamApi { kind, .. } => matches!(
                kind.as_str(),
                "overloaded_error" | "api_error" | "rate_limit_error"
            ),
            Self::Transport(_) | Self::Stream(_) => true,
            Self::Config(_) => false,
        }
    }

    /// The API refused the request itself (400 / 413 / 422, or an in-stream
    /// `invalid_request_error`): resending the same history fails the same way.
    #[must_use]
    pub fn is_request_rejection(&self) -> bool {
        match self {
            Self::Api { status, .. } => matches!(status, 400 | 413 | 422),
            Self::StreamApi { kind, .. } => {
                matches!(kind.as_str(), "invalid_request_error" | "request_too_large")
            }
            _ => false,
        }
    }

    /// A request rejection that blames an image (dimensions, format, corrupt data, too many).
    #[must_use]
    pub fn is_image_rejection(&self) -> bool {
        let msg = match self {
            Self::Api { message, .. } | Self::StreamApi { message, .. } => message,
            _ => return false,
        };
        let m = msg.to_ascii_lowercase();
        self.is_request_rejection() && (m.contains("image") || m.contains("media"))
    }

    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// An id for a tool call whose server sent none. The engine pairs a result with its call by
/// this id, a front end keys its tool-call updates by it, and both live for the whole
/// session: so it carries random bits and never repeats (`call_<12 hex>_<block>`), where a
/// plain `call_<block>` came back on every response.
#[must_use]
pub fn synthetic_call_id(block: usize) -> String {
    let salt = uuid::Uuid::new_v4().simple().to_string();
    format!("call_{}_{block}", &salt[..12])
}

/// Which provider a client talks to, for the session record. Never a credential.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderId {
    /// `anthropic`, `openai-compatible`, `opencode`, `openrouter`, `openai`, `codex`; empty
    /// for a test double.
    pub name: String,
    pub base_url: String,
}

/// The only boundary between the agent loop and a model provider.
pub trait LlmClient: Send + Sync {
    /// Model id requests are sent with.
    fn model(&self) -> &str;

    /// The provider behind this client. Histories are not portable between providers, so a
    /// resumed session checks it.
    fn provider(&self) -> ProviderId {
        ProviderId::default()
    }

    /// Send one request. The response arrives as a stream of events, each block as soon as
    /// it is finished; retries happen inside and show up as [`LlmEvent::Retry`]. Must be
    /// called inside a Tokio runtime. Dropping the stream cancels the request.
    fn send(&self, req: &Request<'_>) -> LlmStream;
}
