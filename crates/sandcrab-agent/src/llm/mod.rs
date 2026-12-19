//! LLM client abstraction. [`anthropic::AnthropicClient`] talks to the Anthropic Messages
//! API (streaming); [`openai_chat::OpenAiChatClient`] talks to any OpenAI-compatible Chat
//! Completions server and [`openai_responses::OpenAiResponsesClient`] to the OpenAI
//! Responses API, each translating at its boundary; [`fake::ScriptedLlm`] replays a script
//! for tests. [`provider`] picks one and holds the credential; [`retry`] is the retry
//! policy they share.

pub mod anthropic;
pub mod fake;
pub mod http;
pub mod openai_chat;
pub mod openai_responses;
pub mod opencode_go;
pub mod provider;
pub mod retry;
pub mod siwc;
pub mod sse;
pub mod token_file;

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

/// The error kind of a request that does not fit the model's context window, on every
/// provider that says so with a code (`context_length_exceeded`).
pub const KIND_CONTEXT: &str = "context_length_exceeded";

/// What a failed model request means to its caller. See [`LlmError::class`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// The key is missing, wrong or not allowed (401 / 403).
    Auth,
    /// The account is out of credits or over its budget.
    Credits,
    /// The model does not exist at this provider.
    ModelUnavailable,
    RateLimited,
    /// The conversation does not fit the model's context window. Nothing is wrong with the
    /// history: it is too long.
    ContextTooLong,
    /// The request was refused over an image in it.
    ImageRejected,
    /// The request was refused for another reason: sending the same history again fails the
    /// same way.
    InvalidRequest,
    /// Network trouble, a broken stream, an overloaded or failing server: retried by the
    /// client, and this is what is left when the retries ran out.
    Transient,
    Other,
}

/// The phrases with which an API without an error code says "the prompt is too long".
/// Anthropic: `prompt is too long: N tokens > M maximum`, `input length and max_tokens
/// exceed context limit`. OpenAI-compatible servers that send no `code`: `This model's
/// maximum context length is N tokens`, `... exceeds the context window ...`.
#[must_use]
pub fn says_context_too_long(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "prompt is too long",
        "exceed context limit",
        "context_length_exceeded",
        "maximum context length",
        "context length exceeded",
        "exceeds the context window",
        "exceeds the model's context window",
        "context window exceeded",
    ]
    .iter()
    .any(|p| m.contains(p))
}

/// The phrases with which an API without an error code blames an image. Anthropic names the
/// block (`messages.2.content.0.image.source...`) or says `Could not process image`,
/// `image exceeds 5 MB`, `image dimensions exceed`, `too many images`; OpenAI-compatible
/// servers name the part (`image_url`) or say the model takes no image input.
#[must_use]
pub fn says_image(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        ".image.source",
        "could not process image",
        "image exceeds",
        "image dimensions",
        "too many images",
        "invalid image",
        "unsupported image",
        "image_url",
        "input_image",
        "image input",
        "support image",
        "support vision",
    ]
    .iter()
    .any(|p| m.contains(p))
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

    /// What kind of failure this is, for callers that act on it (the engine: compact,
    /// drop images, roll back or keep the turn; a front end: which error to report).
    ///
    /// Decided from what the provider said in a structured way, in this order: the kind a
    /// client normalised ([`KIND_CONTEXT`], [`openai_chat::KIND_NO_CREDITS`],
    /// [`openai_chat::KIND_MODEL`]), the provider's error type, the HTTP status. Only where
    /// an API has no code for a case (Anthropic reports an over-long prompt and a bad image
    /// as a plain `invalid_request_error`) is the message read, and then against a short
    /// list of the phrases that API uses ([`says_context_too_long`], [`says_image`]).
    #[must_use]
    pub fn class(&self) -> ErrorClass {
        let (status, kind, message) = match self {
            Self::Api {
                status,
                kind,
                message,
                ..
            } => (Some(*status), kind.as_str(), message.as_str()),
            Self::StreamApi { kind, message } => (None, kind.as_str(), message.as_str()),
            Self::Transport(_) | Self::Stream(_) => return ErrorClass::Transient,
            Self::Config(_) => return ErrorClass::Other,
        };
        match kind {
            openai_chat::KIND_NO_CREDITS => return ErrorClass::Credits,
            openai_chat::KIND_MODEL => return ErrorClass::ModelUnavailable,
            KIND_CONTEXT | "request_too_large" => return ErrorClass::ContextTooLong,
            "authentication_error" | "permission_error" => return ErrorClass::Auth,
            "rate_limit_error" => return ErrorClass::RateLimited,
            "overloaded_error" | "api_error" => return ErrorClass::Transient,
            _ => {}
        }
        let rejected = match status {
            Some(401 | 403) => return ErrorClass::Auth,
            Some(413) => return ErrorClass::ContextTooLong,
            Some(429) => return ErrorClass::RateLimited,
            Some(408 | 409) => return ErrorClass::Transient,
            Some(s) if s >= 500 => return ErrorClass::Transient,
            Some(400 | 422) => true,
            Some(_) => false,
            None => kind == "invalid_request_error",
        };
        if !rejected {
            ErrorClass::Other
        } else if says_context_too_long(message) {
            ErrorClass::ContextTooLong
        } else if says_image(message) {
            ErrorClass::ImageRejected
        } else {
            ErrorClass::InvalidRequest
        }
    }

    /// The API refused the request itself (400 / 413 / 422, or an in-stream
    /// `invalid_request_error`): resending the same history fails the same way.
    #[must_use]
    pub fn is_request_rejection(&self) -> bool {
        match self {
            Self::Api { status, .. } => matches!(status, 400 | 413 | 422),
            Self::StreamApi { kind, .. } => {
                matches!(
                    kind.as_str(),
                    "invalid_request_error" | "request_too_large" | KIND_CONTEXT
                )
            }
            _ => false,
        }
    }

    /// A request rejection that blames an image (dimensions, format, corrupt data, too many).
    #[must_use]
    pub fn is_image_rejection(&self) -> bool {
        self.class() == ErrorClass::ImageRejected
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
    /// `anthropic`, `openai-compatible`, `opencode-go`, `openrouter`, `subq`, `openai`, `chatgpt`; empty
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

    /// The model's context window in tokens, when the provider says what it is (OpenCode
    /// Go's model list). `None`: the engine's own figure for the model family applies.
    fn context_window(&self) -> Option<u64> {
        None
    }

    /// Send one request. The response arrives as a stream of events, each block as soon as
    /// it is finished; retries happen inside and show up as [`LlmEvent::Retry`]. Must be
    /// called inside a Tokio runtime. Dropping the stream cancels the request.
    fn send(&self, req: &Request<'_>) -> LlmStream;

    /// Extra input the next live request will include beyond its visible messages.
    /// Used when sizing context before inference, never for summary requests.
    fn pending_input_tokens(&self) -> u64 {
        0
    }

    /// Summary inference uses the same prefix as a turn. Middleware that supplies
    /// transient evidence for live requests must leave it out of this path.
    fn send_summary(&self, req: &Request<'_>) -> LlmStream {
        self.send(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(status: u16, kind: &str, message: &str) -> LlmError {
        LlmError::Api {
            status,
            kind: kind.into(),
            message: message.into(),
            retry_after: None,
        }
    }

    fn stream(kind: &str, message: &str) -> LlmError {
        LlmError::StreamApi {
            kind: kind.into(),
            message: message.into(),
        }
    }

    /// L6: a failure is classified from the status and the provider's error type; words are
    /// read only for the two cases an API has no code for, against that API's own phrases.
    #[test]
    fn failures_are_classified_from_structure_not_from_any_word() {
        use ErrorClass::{
            Auth, ContextTooLong, Credits, ImageRejected, InvalidRequest, ModelUnavailable, Other,
            RateLimited, Transient,
        };
        let inv = "invalid_request_error";
        let cases = [
            // The context window, as each provider says it.
            (
                api(
                    400,
                    inv,
                    "prompt is too long: 215001 tokens > 200000 maximum",
                ),
                ContextTooLong,
            ),
            (
                api(
                    400,
                    inv,
                    "input length and `max_tokens` exceed context limit: 1 + 2 > 3",
                ),
                ContextTooLong,
            ),
            (
                api(413, "request_too_large", "Request too large"),
                ContextTooLong,
            ),
            (api(400, KIND_CONTEXT, "anything at all"), ContextTooLong),
            (
                api(
                    400,
                    inv,
                    "This model's maximum context length is 128000 tokens.",
                ),
                ContextTooLong,
            ),
            (stream(KIND_CONTEXT, "Too long."), ContextTooLong),
            (stream(inv, "prompt is too long"), ContextTooLong),
            // An image, as each provider says it.
            (
                api(
                    400,
                    inv,
                    "messages.2.content.0.content.1.image.source.base64: too big",
                ),
                ImageRejected,
            ),
            (api(400, inv, "Could not process image"), ImageRejected),
            (
                api(400, inv, "Invalid image_url: unsupported format"),
                ImageRejected,
            ),
            // Words that used to be read as "image" or as a sign-in problem and are neither.
            (
                api(
                    400,
                    inv,
                    "tools.3.custom.name: media_player is not a valid tool name",
                ),
                InvalidRequest,
            ),
            (
                api(
                    400,
                    inv,
                    "messages.4: the file /work/image.png was named twice",
                ),
                InvalidRequest,
            ),
            (api(500, "api_error", "image service down"), Transient),
            (api(529, "overloaded_error", "busy"), Transient),
            // Status and type decide the rest.
            (api(401, "authentication_error", "bad key"), Auth),
            (api(403, "http_error", "prompt is too long"), Auth),
            (
                api(400, openai_chat::KIND_NO_CREDITS, "out of credits"),
                Credits,
            ),
            (
                api(400, openai_chat::KIND_MODEL, "no such model"),
                ModelUnavailable,
            ),
            (api(429, "rate_limit_error", "slow down"), RateLimited),
            (api(404, "not_found_error", "nothing here"), Other),
            (stream("overloaded_error", "busy"), Transient),
            (stream("rate_limit_error", "slow"), RateLimited),
            (stream("unknown", "image"), Other),
            (LlmError::Transport("reset".into()), Transient),
            (LlmError::Config("no key".into()), Other),
        ];
        for (e, want) in cases {
            assert_eq!(e.class(), want, "{e}");
        }
        // The old predicates agree with the class.
        assert!(api(400, inv, "Could not process image").is_image_rejection());
        assert!(!api(400, inv, "a tool named media_player").is_image_rejection());
        assert!(stream(KIND_CONTEXT, "x").is_request_rejection());
    }
}
