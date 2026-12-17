//! OpenAI Responses API client: raw HTTP + SSE like the other clients, behind the same
//! [`LlmClient`].
//!
//! The engine's history stays Anthropic-shaped; this client translates at its boundary, in
//! both directions ([`request`] out, [`stream`] in). Requests are stateless (`store:
//! false`): the whole history is sent each time, and what the model reasoned comes back as
//! encrypted reasoning items that are stored in the history and sent back with it.
//!
//! The credential is a [`TokenSource`]: a fixed API key, or a sign-in that refreshes. A 401
//! is given to the source once ([`TokenSource::renew_rejected`]); when it has a new
//! credential the request is sent again.

pub mod request;
pub mod stream;

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use self::request::{BodyOptions, Instructions};
use self::stream::ResponsesAccumulator;
use super::openai_chat::{ErrorContext, api_error, redact};
use super::provider::{Secret, TokenSource};
use super::retry::pause_or_fail;
use super::sse::SseParser;
use super::{EventSink, LlmClient, LlmError, LlmEvent, LlmStream, ProviderId, Request, Response};

/// What the client appends to the base URL.
pub const PATH: &str = "/responses";

/// Request fields this client sends that a server may not know, with what to do about each.
pub const OPTIONAL_FIELDS: [(&str, &str); 7] = [
    ("reasoning.effort", "run without --effort"),
    (
        "reasoning.summary",
        "set SANDCRAB_AGENT_REASONING_SUMMARY=0 (this model has no reasoning summaries)",
    ),
    ("encrypted_content", "run with --echo-reasoning=false"),
    ("max_output_tokens", "run without --max-tokens"),
    (
        "prompt_cache_key",
        "this server does not take a prompt cache key",
    ),
    ("input_image", "this model does not accept images"),
    (
        "reasoning",
        "this model takes no reasoning options: run without --effort and set \
         SANDCRAB_AGENT_REASONING_SUMMARY=0",
    ),
];

#[derive(Debug, Clone)]
pub struct OpenAiResponsesConfig {
    /// Up to and including the version segment (`https://api.openai.com/v1`); the client
    /// appends `/responses`.
    pub base_url: String,
    pub model: String,
    /// `None`: no `Authorization` header (a local server).
    pub token: Option<Arc<dyn TokenSource>>,
    /// Provider name for messages and the session record (`openai`, `chatgpt`,
    /// `openai-compatible`).
    pub provider: String,
    /// Sent as `max_output_tokens` when set; otherwise the server's default applies.
    pub max_output_tokens: Option<u32>,
    /// The engine's effort, sent unchanged as `reasoning.effort`.
    pub effort: Option<String>,
    /// Ask for encrypted reasoning and send stored reasoning items back with the history.
    pub echo_reasoning: bool,
    /// Ask for reasoning summaries (shown as thinking).
    pub reasoning_summary: bool,
    /// Sent as `prompt_cache_key`: one value per session keeps its requests on one cache.
    pub prompt_cache_key: Option<String>,
    pub instructions: Instructions,
    /// Extra request headers (never credentials).
    pub extra_headers: Vec<(String, String)>,
    /// The ChatGPT plan endpoint (provider `chatgpt`): the body is cut to what it accepts
    /// ([`request::restrict_to_plan`]).
    pub plan_restricted: bool,
}

impl OpenAiResponsesConfig {
    #[must_use]
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            token: None,
            provider: "openai-compatible".into(),
            max_output_tokens: None,
            effort: None,
            echo_reasoning: true,
            reasoning_summary: true,
            prompt_cache_key: None,
            instructions: Instructions::Field,
            extra_headers: Vec::new(),
            plan_restricted: false,
        }
    }
}

/// Cheap to clone: the HTTP client and the configuration are shared.
#[derive(Debug, Clone)]
pub struct OpenAiResponsesClient {
    http: reqwest::Client,
    cfg: Arc<OpenAiResponsesConfig>,
}

impl OpenAiResponsesClient {
    pub fn new(cfg: OpenAiResponsesConfig) -> Result<Self, LlmError> {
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
    pub fn config(&self) -> &OpenAiResponsesConfig {
        &self.cfg
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!("{}{PATH}", self.cfg.base_url.trim_end_matches('/'))
    }

    /// The JSON request body (see [`request`] for the translation).
    #[must_use]
    pub fn build_body(&self, req: &Request<'_>) -> Value {
        let mut body = request::body(
            req,
            &BodyOptions {
                model: &self.cfg.model,
                max_output_tokens: self.cfg.max_output_tokens,
                effort: self.cfg.effort.as_deref(),
                echo_reasoning: self.cfg.echo_reasoning,
                reasoning_summary: self.cfg.reasoning_summary,
                prompt_cache_key: self.cfg.prompt_cache_key.as_deref(),
                instructions: self.cfg.instructions,
            },
        );
        if self.cfg.plan_restricted {
            request::restrict_to_plan(&mut body);
        }
        body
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
                    LlmError::Config("the credential has characters a header cannot carry".into())
                })?;
            v.set_sensitive(true);
            rb = rb.header(reqwest::header::AUTHORIZATION, v);
        }
        let from_source = self.cfg.token.as_ref().map(|t| t.headers());
        for (name, value) in from_source.iter().flatten().chain(&self.cfg.extra_headers) {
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
                path: PATH,
                optional_fields: &OPTIONAL_FIELDS,
            };
            return Err(api_error(status.as_u16(), &text, retry_after, &ctx));
        }

        let mut parser = SseParser::default();
        let mut acc = ResponsesAccumulator::default();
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

    /// One attempt: ask the source for the credential, send. The credential comes back
    /// with the result so a 401 can be handed to the source.
    async fn attempt(
        &self,
        body: &[u8],
        sink: &mut dyn EventSink,
    ) -> (Option<Secret>, Result<Response, LlmError>) {
        let secret = match &self.cfg.token {
            Some(t) => match t.token().await {
                Ok(s) => Some(s),
                Err(e) => return (None, Err(e)),
            },
            None => None,
        };
        let res = self
            .send_once(body, secret.as_ref(), sink)
            .await
            .map_err(|e| redact(e, secret.as_ref()));
        (secret, res)
    }

    /// One request with retries, like the other clients: a failed attempt that may be
    /// retried is announced with [`LlmEvent::Retry`] and sent again with the same bytes.
    /// The credential is asked for before every attempt; a 401 is given to its source
    /// once, and the request is sent again when the source has a new credential.
    async fn send_with_retries(
        &self,
        body: &[u8],
        sink: &mut dyn EventSink,
    ) -> Result<Response, LlmError> {
        let mut attempt = 0;
        let mut renewed = false;
        loop {
            attempt += 1;
            let (secret, res) = self.attempt(body, sink).await;
            let e = match res {
                Ok(r) => return Ok(r),
                Err(e) => e,
            };
            if let (LlmError::Api { status: 401, .. }, Some(t), Some(rejected), false) =
                (&e, &self.cfg.token, &secret, renewed)
            {
                renewed = true;
                match t.renew_rejected(rejected).await {
                    Ok(true) => {
                        sink.on_event(LlmEvent::Retry {
                            attempt,
                            wait: Duration::ZERO,
                            reason: format!(
                                "{} rejected the credential (HTTP 401); it was renewed",
                                self.cfg.provider
                            ),
                        });
                        continue;
                    }
                    Ok(false) => return Err(e),
                    // Why the renewal failed says more than the 401 it tried to cure.
                    Err(renewal) => return Err(redact(renewal, Some(rejected))),
                }
            }
            pause_or_fail(e, attempt, sink).await?;
        }
    }
}

impl LlmClient for OpenAiResponsesClient {
    fn model(&self) -> &str {
        &self.cfg.model
    }

    fn provider(&self) -> ProviderId {
        ProviderId {
            name: self.cfg.provider.clone(),
            base_url: self.cfg.base_url.clone(),
        }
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
