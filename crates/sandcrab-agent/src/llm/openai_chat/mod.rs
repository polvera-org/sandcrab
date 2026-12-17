//! OpenAI-compatible Chat Completions client: raw HTTP + SSE like the Anthropic client,
//! behind the same [`LlmClient`].
//!
//! The engine's history stays Anthropic-shaped; this client translates at its boundary, in
//! both directions ([`request`] out, [`stream`] in). What does not exist in this API is
//! dropped on the way out: adaptive thinking configuration, beta headers, the server-side
//! refusal fallback, and (unless `cache_control` is on) cache breakpoints. Reasoning text
//! comes back as a `thinking` block without a signature and is not sent back unless
//! `echo_reasoning` is on.
//!
//! The Responses client ([`super::openai_responses`]) is the sibling of this module: its own
//! `request` / `stream` pair, the shared [`SseParser`] and retry policy, and the error
//! helpers here.

pub mod request;
pub mod stream;

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use self::request::BodyOptions;
use self::stream::ChatAccumulator;
use super::provider::{Secret, TokenSource};
use super::retry::pause_or_fail;
use super::sse::SseParser;
use super::{EventSink, LlmClient, LlmError, LlmEvent, LlmStream, ProviderId, Request, Response};

/// The error kind of an account without credits or over its budget. Never retried.
pub const KIND_NO_CREDITS: &str = "insufficient_credits";
pub const KIND_MODEL: &str = "model_not_available";
/// The error kind of a key whose workspace has no subscription to the plan (OpenCode Go).
/// Never retried.
pub const KIND_ENTITLEMENT: &str = "entitlement_error";

#[derive(Debug, Clone)]
pub struct OpenAiChatConfig {
    /// Up to and including the version segment (`https://host/v1`); the client appends
    /// `/chat/completions`.
    pub base_url: String,
    pub model: String,
    /// `None`: no `Authorization` header (a local server).
    pub token: Option<Arc<dyn TokenSource>>,
    /// Provider name for messages (`opencode-go`, `openai-compatible`).
    pub provider: String,
    /// Sent as `max_tokens` when set; otherwise the server's default applies.
    pub max_tokens: Option<u32>,
    /// The engine's effort; sent as `reasoning_effort` (`xhigh` / `max` become `high`).
    pub effort: Option<String>,
    /// Send stored reasoning back with assistant messages: `reasoning_details` unchanged
    /// where the server sent them, else the text in the field it arrived in. Some servers
    /// require it for tool-calling turns, others reject it.
    pub echo_reasoning: bool,
    /// Send `cache_control` breakpoints on the system prompt and the last message.
    pub cache_control: bool,
    /// Extra request headers (never credentials).
    pub extra_headers: Vec<(String, String)>,
}

impl OpenAiChatConfig {
    #[must_use]
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            token: None,
            provider: "openai-compatible".into(),
            max_tokens: None,
            effort: None,
            echo_reasoning: false,
            cache_control: false,
            extra_headers: Vec::new(),
        }
    }
}

/// Cheap to clone: the HTTP client and the configuration are shared.
#[derive(Debug, Clone)]
pub struct OpenAiChatClient {
    http: reqwest::Client,
    cfg: Arc<OpenAiChatConfig>,
}

/// What an error message may name: never the credential itself.
#[derive(Debug, Clone, Copy)]
pub struct ErrorContext<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub base_url: &'a str,
    /// Where the key came from (`$OPENCODE_API_KEY`), if there is one.
    pub key_origin: Option<&'a str>,
    /// What the client appends to the base URL (`/chat/completions`).
    pub path: &'a str,
    /// Request fields this client sends that a server may not know, each with what to do
    /// about it.
    pub optional_fields: &'a [(&'a str, &'a str)],
}

/// The parts of an error body, whichever of the common shapes it has:
/// `{"error": {"message", "type", "code", "param"}}`, `{"error": "text"}`,
/// `{"message": ...}` or `{"detail": ...}`.
#[derive(Debug, Default)]
struct ErrorBody {
    kind: Option<String>,
    code: Option<String>,
    param: Option<String>,
    message: Option<String>,
}

fn error_body(v: &Value) -> ErrorBody {
    let text = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let e = &v["error"];
    if e.is_object() {
        ErrorBody {
            kind: text(&e["type"]),
            code: text(&e["code"]),
            param: text(&e["param"]),
            message: text(&e["message"]),
        }
    } else {
        ErrorBody {
            message: text(e)
                .or_else(|| text(&v["message"]))
                .or_else(|| text(&v["detail"])),
            ..ErrorBody::default()
        }
    }
}

/// Request fields and headers this client sends that a compatible server may not know,
/// with what to do about each.
pub const OPTIONAL_FIELDS: [(&str, &str); 7] = [
    ("reasoning_effort", "run without --effort"),
    ("cache_control", "run with --cache-control=false"),
    ("max_tokens", "run without --max-tokens"),
    ("reasoning_details", "run with --echo-reasoning=false"),
    ("reasoning_content", "run with --echo-reasoning=false"),
    (
        "stream_options",
        "this server does not report usage in streams",
    ),
    ("image_url", "this model does not accept images"),
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Map an HTTP error answer to [`LlmError::Api`] with a kind the retry logic understands
/// and a message that says what to do. `status` is kept as received.
#[must_use]
pub fn api_error(
    status: u16,
    body: &str,
    retry_after: Option<Duration>,
    ctx: &ErrorContext<'_>,
) -> LlmError {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let b = error_body(&v);
    let server: String = b
        .message
        .clone()
        .unwrap_or_else(|| body.trim().to_owned())
        .chars()
        .take(500)
        .collect();
    let words = format!(
        "{} {} {}",
        b.kind.as_deref().unwrap_or_default(),
        b.code.as_deref().unwrap_or_default(),
        server
    )
    .to_ascii_lowercase();

    // A ChatGPT plan's usage limit (Sign in with ChatGPT): waiting for the reset is the
    // only cure, so it is not retried either.
    let plan_limit = matches!(status, 403 | 429)
        && contains_any(
            &words,
            &[
                "subscription_sharing_usage_limit_exceeded",
                "subscription_sharing_usage_unavailable",
                "usage_limit_reached",
                "usage_not_included",
            ],
        );
    let no_credits = status == 402
        || matches!(status, 400 | 403 | 429)
            && contains_any(
                &words,
                &[
                    "insufficient_quota",
                    "insufficient credit",
                    "insufficient_credit",
                    "insufficient balance",
                    "insufficient funds",
                    "out of credits",
                    "no credits",
                    "not enough credits",
                    "credit balance",
                    "billing",
                    "budget",
                    "payment required",
                    "exceeded your current quota",
                ],
            );
    let model_missing = contains_any(&words, &["model_not_found", "model_not_available"])
        || (matches!(status, 400 | 404)
            && words.contains("model")
            && contains_any(
                &words,
                &[
                    "not found",
                    "does not exist",
                    "not exist",
                    "no endpoints",
                    "invalid model",
                    "not a valid model",
                ],
            ));

    // OpenCode Go answers a key of a workspace without a subscription with 403 and an
    // `EntitlementError`: not a bad key, and nothing to retry.
    let entitlement = status == 403
        && ctx.provider == super::opencode_go::NAME
        && body.to_ascii_lowercase().contains("entitlementerror");

    let key = ctx.key_origin;
    let chatgpt = ctx.provider == "chatgpt";
    let (kind, hint) = if entitlement {
        (
            KIND_ENTITLEMENT.to_owned(),
            super::opencode_go::ENTITLEMENT_MESSAGE.to_owned(),
        )
    } else if plan_limit {
        (
            KIND_NO_CREDITS.to_owned(),
            format!(
                "the ChatGPT plan's usage limit is reached{}: wait for the reset or change the \
                 plan (not retried)",
                reset_time(&v, retry_after)
                    .map(|t| format!(" (it resets {t})"))
                    .unwrap_or_default()
            ),
        )
    } else if chatgpt && status == 401 {
        // The server's text speaks of API keys; the sign-in is what to renew.
        return LlmError::Api {
            status,
            kind: "authentication_error".to_owned(),
            message: "the ChatGPT sign-in was not accepted: sign in again with `crab login \
                      chatgpt`"
                .to_owned(),
            retry_after,
        };
    } else if no_credits {
        (
            KIND_NO_CREDITS.to_owned(),
            format!(
                "the {} account{} is out of credits or over its budget: add credits or raise \
                 the limit (not retried)",
                ctx.provider,
                key.map(|k| format!(" behind {k}")).unwrap_or_default()
            ),
        )
    } else if matches!(status, 401 | 403) {
        let kind = if status == 401 {
            "authentication_error"
        } else {
            "permission_error"
        };
        let hint = match key {
            Some(k) => format!(
                "{} did not accept the key from {k}: check it is a valid {} key with access \
                 to model `{}`",
                ctx.base_url, ctx.provider, ctx.model
            ),
            None => format!(
                "{} wants a key and none was sent: name its variable with --api-key-env",
                ctx.base_url
            ),
        };
        (kind.to_owned(), hint)
    } else if model_missing {
        (
            KIND_MODEL.to_owned(),
            format!(
                "model `{}` is not available at {}: choose another with --model",
                ctx.model, ctx.base_url
            ),
        )
    } else if status == 404 {
        (
            "not_found_error".to_owned(),
            format!(
                "nothing answers at {}{}: check --base-url (it ends with the version segment, \
                 e.g. /v1) and --model `{}`",
                ctx.base_url.trim_end_matches('/'),
                ctx.path,
                ctx.model
            ),
        )
    } else if status == 429 {
        (
            "rate_limit_error".to_owned(),
            format!("rate limited by {}", ctx.provider),
        )
    } else if matches!(status, 400 | 413 | 422)
        && [&b.code, &b.kind]
            .iter()
            .any(|c| c.as_deref() == Some(crate::llm::KIND_CONTEXT))
    {
        // The server said so with its code: nothing to guess from the message.
        (
            crate::llm::KIND_CONTEXT.to_owned(),
            "the conversation no longer fits the model's context window".to_owned(),
        )
    } else if matches!(status, 400 | 422) {
        // Name what was refused: the server's `param`, the parameter of an `Unsupported
        // parameter: <name>` message, or a field of ours it mentions.
        let named = b
            .param
            .clone()
            .or_else(|| unsupported_parameter(&server))
            .map(|p| (p, None))
            .or_else(|| {
                ctx.optional_fields
                    .iter()
                    .find(|(f, _)| words.contains(f))
                    .map(|(f, advice)| ((*f).to_owned(), Some(*advice)))
            });
        let hint = match named {
            Some((field, advice)) => {
                let advice = advice
                    .or_else(|| {
                        ctx.optional_fields
                            .iter()
                            .find(|(f, _)| field.contains(f))
                            .map(|(_, a)| *a)
                    })
                    .map(|a| format!(": {a}"))
                    .unwrap_or_default();
                format!(
                    "{} rejected the request field `{field}`{advice}",
                    ctx.provider
                )
            }
            None => String::new(),
        };
        ("invalid_request_error".to_owned(), hint)
    } else {
        (
            b.kind.or(b.code).unwrap_or_else(|| "http_error".to_owned()),
            String::new(),
        )
    };

    let message = match (server.is_empty(), hint.is_empty()) {
        (_, true) => server,
        (true, false) => hint,
        (false, false) => format!("{hint} (server: {server})"),
    };
    LlmError::Api {
        status,
        kind,
        message,
        retry_after,
    }
}

/// `temperature` from `Unsupported parameter: temperature` (the ChatGPT plan endpoint's
/// `{"detail": ...}`).
fn unsupported_parameter(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    let at = lower.find("unsupported parameter")? + "unsupported parameter".len();
    let name: String = message[at..]
        .trim_start_matches([':', ' ', '\'', '"', '`'])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']'))
        .collect();
    (!name.is_empty()).then_some(name)
}

/// When a usage limit resets, when the answer says so: `resets_at` (Unix seconds),
/// `resets_in_seconds` (in the error object or at the top), else `Retry-After`. Never
/// guessed.
fn reset_time(v: &Value, retry_after: Option<Duration>) -> Option<String> {
    let field = |k: &str| v["error"][k].as_i64().or_else(|| v[k].as_i64());
    if let Some(at) = field("resets_at").and_then(|t| chrono::DateTime::from_timestamp(t, 0)) {
        return Some(format!("at {}", at.format("%Y-%m-%d %H:%M UTC")));
    }
    let secs = field("resets_in_seconds")
        .and_then(|s| u64::try_from(s).ok())
        .or_else(|| retry_after.map(|d| d.as_secs()))?;
    Some(match secs {
        0..=89 => format!("in {secs} s"),
        90..=5399 => format!("in about {} min", secs.div_ceil(60)),
        _ => format!("in about {} h", secs.div_ceil(3600)),
    })
}

/// An `{"error": ...}` chunk inside a stream. Kinds are normalized so that overloads and
/// rate limits are retried like the Anthropic client's.
#[must_use]
pub fn stream_error(chunk: &Value) -> LlmError {
    let b = error_body(chunk);
    let code = b.code.as_deref().and_then(|c| c.parse::<u16>().ok());
    let named = b.kind.clone().or_else(|| b.code.clone());
    let kind = match (named.as_deref(), code) {
        (Some("overloaded_error"), _) => "overloaded_error".to_owned(),
        (Some("rate_limit_error" | "rate_limit_exceeded"), _) | (_, Some(429)) => {
            "rate_limit_error".to_owned()
        }
        (Some("server_error" | "api_error" | "internal_error"), _) => "api_error".to_owned(),
        (_, Some(c)) if c == 408 || c >= 500 => "api_error".to_owned(),
        (Some(k), _) => k.to_owned(),
        (None, _) => "unknown".to_owned(),
    };
    LlmError::StreamApi {
        kind,
        message: b.message.unwrap_or_default().chars().take(500).collect(),
    }
}

/// Replace the credential wherever a server echoed it into an error.
pub(crate) fn redact(e: LlmError, secret: Option<&Secret>) -> LlmError {
    let Some(s) = secret else { return e };
    match e {
        LlmError::Api {
            status,
            kind,
            message,
            retry_after,
        } => LlmError::Api {
            status,
            kind: s.redact(&kind),
            message: s.redact(&message),
            retry_after,
        },
        LlmError::StreamApi { kind, message } => LlmError::StreamApi {
            kind: s.redact(&kind),
            message: s.redact(&message),
        },
        LlmError::Transport(m) => LlmError::Transport(s.redact(&m)),
        LlmError::Stream(m) => LlmError::Stream(s.redact(&m)),
        LlmError::Config(m) => LlmError::Config(s.redact(&m)),
    }
}

impl OpenAiChatClient {
    pub fn new(cfg: OpenAiChatConfig) -> Result<Self, LlmError> {
        if cfg.model.trim().is_empty() {
            return Err(LlmError::Config("the model id is empty".into()));
        }
        if !(cfg.base_url.starts_with("http://") || cfg.base_url.starts_with("https://")) {
            return Err(LlmError::Config(format!(
                "base URL `{}` must start with http:// or https://",
                cfg.base_url
            )));
        }
        let http = crate::llm::http::client_builder()
            // Streaming: no total timeout; a stream without a byte for this long is retried.
            .read_timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| LlmError::Config(format!("HTTP client: {e}")))?;
        Ok(Self {
            http,
            cfg: Arc::new(cfg),
        })
    }

    #[must_use]
    pub fn config(&self) -> &OpenAiChatConfig {
        &self.cfg
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        )
    }

    /// The JSON request body (see [`request`] for the translation).
    #[must_use]
    pub fn build_body(&self, req: &Request<'_>) -> Value {
        request::body(
            req,
            &BodyOptions {
                model: &self.cfg.model,
                max_tokens: self.cfg.max_tokens,
                effort: self.cfg.effort.as_deref(),
                echo_reasoning: self.cfg.echo_reasoning,
                cache_control: self.cfg.cache_control,
            },
        )
    }

    async fn send_once(
        &self,
        body: &[u8],
        secret: Option<&Secret>,
        sink: &mut dyn EventSink,
    ) -> Result<Response, LlmError> {
        let mut rb = self
            .http
            .post(self.url())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        if let Some(s) = secret {
            let mut v = reqwest::header::HeaderValue::try_from(format!("Bearer {}", s.expose()))
                .map_err(|_| {
                    LlmError::Config("the API key has characters a header cannot carry".into())
                })?;
            v.set_sensitive(true);
            rb = rb.header(reqwest::header::AUTHORIZATION, v);
        }
        for (name, value) in &self.cfg.extra_headers {
            rb = rb.header(name, value);
        }
        let rb = rb.body(body.to_vec());
        sink.on_event(LlmEvent::RequestSent);
        let mut resp = rb
            .send()
            .await
            .map_err(|e| LlmError::Transport(e.without_url().to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let retry_after = crate::llm::http::retry_after(resp.headers());
            let text = crate::llm::http::error_body(&mut resp).await;
            let origin = self.cfg.token.as_ref().map(|t| t.origin());
            let ctx = ErrorContext {
                provider: &self.cfg.provider,
                model: &self.cfg.model,
                base_url: &self.cfg.base_url,
                key_origin: origin.as_deref(),
                path: "/chat/completions",
                optional_fields: &OPTIONAL_FIELDS,
            };
            return Err(api_error(status.as_u16(), &text, retry_after, &ctx));
        }

        let mut parser = SseParser::default();
        let mut acc = ChatAccumulator::default();
        let mut first = true;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| LlmError::Transport(e.without_url().to_string()))?
        {
            if std::mem::take(&mut first) {
                sink.on_event(LlmEvent::FirstByte);
            }
            for frame in parser.feed(&chunk) {
                acc.apply_frame(&frame, sink)?;
            }
            parser.check()?;
            if acc.is_done() {
                break;
            }
        }
        if let Some(frame) = parser.finish() {
            acc.apply_frame(&frame, sink)?;
        }
        acc.finish(sink)
    }

    /// One request with retries, like the Anthropic client: a failed attempt that may be
    /// retried is announced with [`LlmEvent::Retry`] and sent again with the same bytes.
    /// The credential is asked for before every attempt.
    async fn send_with_retries(
        &self,
        body: &[u8],
        sink: &mut dyn EventSink,
    ) -> Result<Response, LlmError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let secret = match &self.cfg.token {
                Some(t) => Some(t.token().await?),
                None => None,
            };
            let res = self
                .send_once(body, secret.as_ref(), sink)
                .await
                .map_err(|e| redact(e, secret.as_ref()));
            match res {
                Ok(r) => return Ok(r),
                Err(e) => pause_or_fail(e, attempt, sink).await?,
            }
        }
    }
}

impl LlmClient for OpenAiChatClient {
    fn model(&self) -> &str {
        &self.cfg.model
    }

    fn provider(&self) -> ProviderId {
        ProviderId {
            name: self.cfg.provider.clone(),
            base_url: self.cfg.base_url.clone(),
        }
    }

    fn context_window(&self) -> Option<u64> {
        (self.cfg.provider == super::opencode_go::NAME)
            .then(|| super::opencode_go::window(&self.cfg.base_url, &self.cfg.model))
            .flatten()
    }

    fn send(&self, req: &Request<'_>) -> LlmStream {
        let body = match serde_json::to_vec(&self.build_body(req)) {
            Ok(b) => b,
            Err(e) => {
                return LlmStream::failed(LlmError::Config(format!("request encoding: {e}")));
            }
        };
        let me = self.clone();
        LlmStream::spawn(move |mut tx| async move { me.send_with_retries(&body, &mut tx).await })
    }
}

#[cfg(test)]
mod tests;
