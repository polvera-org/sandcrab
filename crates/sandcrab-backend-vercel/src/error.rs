//! Errors of the provider client, and how they map onto [`SandboxError`].
//!
//! The provider answers every refusal as `{"error": {"code", "message", …}}`. The status code
//! alone is not enough to tell them apart (an invalid token is `403`, a plan limit is `400`),
//! so [`classify`] reads `error.code` first and falls back to the status.
//!
//! | Provider answer | [`ErrorKind`] | [`SandboxError`] | Seen live |
//! | --- | --- | --- | --- |
//! | `403` with `invalidToken` or `missingToken` | `Credentials` | `Unavailable` | yes |
//! | other `403` (and `401`) | `Forbidden` | `Unavailable` | no |
//! | `429` | `RateLimited` | `Protocol(LimitExceeded)`, the retry hint in `what` | no (R14) |
//! | `402` | `Payment` | `Unavailable` | no (R14) |
//! | `image_not_ready` | `ImageNotReady` | `Template` | no (R13) |
//! | `404` on create ("Image not found.") | `ImageNotFound` | `Template` | yes |
//! | other `404` | `NotFound` | `NotFound` | yes |
//! | `410 sandbox_stopped` | `SandboxStopped` | `Unavailable` | yes |
//! | other `4xx` (`bad_request`, plan limits, …) | `Refused` | `Backend`, the provider's message as is | yes |
//! | `5xx` | `Server` | `Unavailable` | no |

use std::time::Duration;

use sandcrab_core::SandboxError;
use sandcrab_protocol::ProtocolError;
use serde::Deserialize;

use crate::BACKEND_NAME;

pub type Result<T, E = VercelError> = std::result::Result<T, E>;

/// What a provider refusal means for Sandcrab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The token is invalid or missing: a start error, and what `doctor` reports.
    Credentials,
    /// The token is valid but may not do this (plan, team or project access).
    Forbidden,
    /// Rate limit or quota. [`ApiError::retry_after`] holds the provider's hint.
    RateLimited,
    /// The account cannot pay for this.
    Payment,
    /// The image exists but the provider is still preparing it.
    ImageNotReady,
    /// Create named an image the provider's registry does not have.
    ImageNotFound,
    /// Unknown session, sandbox or command.
    NotFound,
    /// The session has stopped; nothing runs in it any more.
    SandboxStopped,
    /// Any other refusal of the request (validation, plan limit, name taken, …).
    Refused,
    /// The provider failed (`5xx`).
    Server,
}

/// One refusal by the provider. Never holds the token: the client scrubs the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub kind: ErrorKind,
    /// HTTP status.
    pub status: u16,
    /// `error.code`; empty when the body had none.
    pub code: String,
    /// `error.message`, or the start of a body that was not the documented shape.
    pub message: String,
    /// `error.stderr` (file write: what `tar` in the guest said).
    pub stderr: Option<String>,
    /// How long to wait before trying again: `Retry-After`, else `x-ratelimit-reset`.
    pub retry_after: Option<Duration>,
    /// `x-ratelimit-limit` of the bucket that refused.
    pub limit: Option<u64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "vercel API answered {}", self.status)?;
        if !self.code.is_empty() {
            write!(f, " {}", self.code)?;
        }
        write!(f, ": {}", self.message)?;
        if let Some(stderr) = self.stderr.as_deref().filter(|s| !s.trim().is_empty()) {
            write!(f, " ({})", stderr.trim())?;
        }
        if let Some(after) = self.retry_after {
            write!(f, " (retry after {} s)", after.as_secs())?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// Replace every occurrence of `secret` in the provider's text.
    pub(crate) fn scrub(&mut self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        for text in [&mut self.code, &mut self.message] {
            if text.contains(secret) {
                *text = text.replace(secret, "[redacted]");
            }
        }
        if let Some(stderr) = self.stderr.as_mut().filter(|s| s.contains(secret)) {
            *stderr = stderr.replace(secret, "[redacted]");
        }
    }
}

/// Everything the provider client can fail with.
#[derive(Debug, Clone, thiserror::Error)]
pub enum VercelError {
    /// The `[vercel]` table is wrong (missing id, image without a digest, bad API base, …).
    #[error("invalid vercel config: {0}")]
    Config(String),

    /// The token could not be loaded (no source, unsafe file mode, empty, …).
    #[error("vercel credentials: {0}")]
    Credentials(String),

    /// The provider refused the call.
    #[error(transparent)]
    Api(#[from] ApiError),

    /// A local limiter refused before anything was sent. Nothing queues.
    #[error("local {what} rate limit reached, retry after {} ms", retry_after.as_millis())]
    LocalLimit {
        what: &'static str,
        /// The limiter's burst size.
        limit: u64,
        retry_after: Duration,
    },

    /// The provider could not be reached, or the connection broke. The call may have run.
    #[error("vercel API unreachable ({op}): {detail}")]
    Transport { op: &'static str, detail: String },

    /// No answer within the deadline. The call may have run.
    #[error("vercel API call `{op}` timed out after {after:?}")]
    Timeout { op: &'static str, after: Duration },

    /// A `2xx` answer that is not the recorded shape.
    #[error("unexpected answer from the vercel API ({op}): {detail}")]
    Decode { op: &'static str, detail: String },
}

impl VercelError {
    /// The kind of a provider refusal; `None` for local and transport errors.
    #[must_use]
    pub fn kind(&self) -> Option<ErrorKind> {
        match self {
            Self::Api(e) => Some(e.kind),
            _ => None,
        }
    }

    /// The wait the provider (or a local limiter) asked for.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Api(e) => e.retry_after,
            Self::LocalLimit { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// True for an unknown session, sandbox or command: what a repeated delete answers.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        self.kind() == Some(ErrorKind::NotFound)
    }
}

fn limit_exceeded(what: &str, limit: u64, retry_after: Option<Duration>) -> SandboxError {
    let what = match retry_after {
        Some(after) => format!("{what} (retry after {} s)", after.as_secs().max(1)),
        None => what.to_owned(),
    };
    SandboxError::Protocol(ProtocolError::LimitExceeded { what, limit })
}

impl From<VercelError> for SandboxError {
    fn from(err: VercelError) -> Self {
        match err {
            VercelError::Config(m) => Self::InvalidConfig(format!("vercel: {m}")),
            VercelError::Credentials(m) => Self::InvalidConfig(format!("vercel credentials: {m}")),
            VercelError::LocalLimit {
                what,
                limit,
                retry_after,
            } => limit_exceeded(&format!("vercel {what} calls"), limit, Some(retry_after)),
            VercelError::Transport { .. }
            | VercelError::Timeout { .. }
            | VercelError::Decode { .. } => Self::Unavailable(err.to_string()),
            VercelError::Api(api) => match api.kind {
                ErrorKind::RateLimited => limit_exceeded(
                    "vercel API requests",
                    api.limit.unwrap_or(0),
                    api.retry_after,
                ),
                ErrorKind::Credentials => {
                    Self::Unavailable(format!("vercel rejected the token: {}", api.message))
                }
                ErrorKind::Forbidden
                | ErrorKind::Payment
                | ErrorKind::SandboxStopped
                | ErrorKind::Server => Self::Unavailable(api.to_string()),
                ErrorKind::ImageNotReady | ErrorKind::ImageNotFound => {
                    Self::Template(format!("vercel image: {}", api.message))
                }
                ErrorKind::NotFound => Self::NotFound {
                    kind: "vercel sandbox",
                    id: api.message,
                },
                ErrorKind::Refused => Self::Backend {
                    backend: BACKEND_NAME.to_owned(),
                    message: api.to_string(),
                },
            },
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    error: ErrorBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    invalid_token: bool,
    #[serde(default)]
    missing_token: bool,
    #[serde(default)]
    stderr: Option<String>,
}

/// The longest piece of an undocumented body kept in an error message.
const RAW_MESSAGE_MAX: usize = 300;

/// Turn a non-`2xx` answer into an [`ApiError`]. `error.code` decides; the status is the
/// fallback for a body without one.
///
/// Built from the provider's documentation and SDK, not from a recorded answer (risks R13
/// and R14): the `429`, `402` and `image_not_ready` branches. The code names tried for a
/// rate limit and for payment are guesses beside the status, which is what decides there.
pub(crate) fn classify(status: u16, body: &[u8]) -> ApiError {
    let parsed = serde_json::from_slice::<Envelope>(body)
        .ok()
        .map(|e| e.error);
    let (code, message, stderr, bad_token) = match parsed {
        Some(b) => (
            b.code.unwrap_or_default(),
            b.message.unwrap_or_default(),
            b.stderr,
            b.invalid_token || b.missing_token,
        ),
        None => {
            let text = String::from_utf8_lossy(body);
            let text: String = text.trim().chars().take(RAW_MESSAGE_MAX).collect();
            (String::new(), text, None, false)
        }
    };
    let kind = if bad_token {
        ErrorKind::Credentials
    } else {
        match (code.as_str(), status) {
            ("image_not_ready", _) => ErrorKind::ImageNotReady,
            ("rate_limited" | "too_many_requests" | "rate_limit_exceeded", _) | (_, 429) => {
                ErrorKind::RateLimited
            }
            ("payment_required", _) | (_, 402) => ErrorKind::Payment,
            ("sandbox_stopped", _) | (_, 410) => ErrorKind::SandboxStopped,
            ("not_found", _) | (_, 404) => ErrorKind::NotFound,
            ("forbidden", _) | (_, 401 | 403) => ErrorKind::Forbidden,
            (_, 500..) => ErrorKind::Server,
            _ => ErrorKind::Refused,
        }
    };
    let message = if message.is_empty() {
        format!("HTTP {status}")
    } else {
        message
    };
    ApiError {
        kind,
        status,
        code,
        message,
        stderr,
        retry_after: None,
        limit: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sandcrab_protocol::codes;

    fn api(status: u16, body: &str) -> ApiError {
        classify(status, body.as_bytes())
    }

    #[test]
    fn code_decides_before_status() {
        let cases: &[(u16, &str, ErrorKind)] = &[
            (
                403,
                r#"{"error":{"code":"forbidden","message":"Not authorized","invalidToken":true}}"#,
                ErrorKind::Credentials,
            ),
            (
                403,
                r#"{"error":{"code":"forbidden","message":"x","missingToken":true}}"#,
                ErrorKind::Credentials,
            ),
            (
                403,
                r#"{"error":{"code":"forbidden","message":"plan"}}"#,
                ErrorKind::Forbidden,
            ),
            (401, "", ErrorKind::Forbidden),
            (
                429,
                r#"{"error":{"code":"whatever","message":"slow down"}}"#,
                ErrorKind::RateLimited,
            ),
            (429, "<html>busy</html>", ErrorKind::RateLimited),
            (
                402,
                r#"{"error":{"code":"payment_required","message":"pay"}}"#,
                ErrorKind::Payment,
            ),
            (402, "", ErrorKind::Payment),
            // Whatever status the provider picks for it, the code decides.
            (
                400,
                r#"{"error":{"code":"image_not_ready","message":"preparing"}}"#,
                ErrorKind::ImageNotReady,
            ),
            (
                409,
                r#"{"error":{"code":"image_not_ready","message":"preparing"}}"#,
                ErrorKind::ImageNotReady,
            ),
            (
                404,
                r#"{"error":{"code":"not_found","message":"Image not found."}}"#,
                ErrorKind::NotFound,
            ),
            (
                410,
                r#"{"error":{"code":"sandbox_stopped","message":"gone"}}"#,
                ErrorKind::SandboxStopped,
            ),
            (
                400,
                r#"{"error":{"code":"bad_request","message":"`timeout` restricted"}}"#,
                ErrorKind::Refused,
            ),
            (
                415,
                r#"{"error":{"message":"Unsupported Media Type"}}"#,
                ErrorKind::Refused,
            ),
            (500, "", ErrorKind::Server),
            (503, r#"{"error":{"code":"internal"}}"#, ErrorKind::Server),
        ];
        for (status, body, kind) in cases {
            assert_eq!(api(*status, body).kind, *kind, "{status} {body}");
        }
    }

    #[test]
    fn undocumented_body_is_kept_short() {
        let e = api(502, &"x".repeat(5000));
        assert_eq!(e.message.len(), RAW_MESSAGE_MAX);
        assert_eq!(api(500, "").message, "HTTP 500");
    }

    #[test]
    fn maps_onto_sandbox_errors_as_the_design_says() {
        let to = |status: u16, body: &str| SandboxError::from(VercelError::Api(api(status, body)));

        // 429: LIMIT_EXCEEDED with the provider's retry hint.
        let mut limited = api(429, "");
        limited.retry_after = Some(Duration::from_secs(7));
        limited.limit = Some(20);
        match SandboxError::from(VercelError::Api(limited)) {
            SandboxError::Protocol(p) => {
                assert_eq!(p.code(), codes::LIMIT_EXCEEDED);
                assert!(p.to_string().contains("retry after 7 s"), "{p}");
                assert!(p.to_string().contains("20"), "{p}");
            }
            other => panic!("{other:?}"),
        }
        match SandboxError::from(VercelError::LocalLimit {
            what: "create",
            limit: 20,
            retry_after: Duration::from_millis(300),
        }) {
            SandboxError::Protocol(p) => assert_eq!(p.code(), codes::LIMIT_EXCEEDED),
            other => panic!("{other:?}"),
        }

        // 402 and 403: UNAVAILABLE with the provider's message.
        for (status, body) in [
            (
                402,
                r#"{"error":{"code":"payment_required","message":"card declined"}}"#,
            ),
            (
                403,
                r#"{"error":{"code":"forbidden","message":"card declined"}}"#,
            ),
            (
                403,
                r#"{"error":{"code":"forbidden","message":"card declined","invalidToken":true}}"#,
            ),
            (
                500,
                r#"{"error":{"code":"internal","message":"card declined"}}"#,
            ),
        ] {
            match to(status, body) {
                SandboxError::Unavailable(m) => assert!(m.contains("card declined"), "{m}"),
                other => panic!("{status}: {other:?}"),
            }
        }

        // image_not_ready and a missing image: TEMPLATE_ERROR.
        assert!(matches!(
            to(
                400,
                r#"{"error":{"code":"image_not_ready","message":"preparing"}}"#
            ),
            SandboxError::Template(_)
        ));
        let mut missing = api(
            404,
            r#"{"error":{"code":"not_found","message":"Image not found."}}"#,
        );
        missing.kind = ErrorKind::ImageNotFound;
        assert!(matches!(
            SandboxError::from(VercelError::Api(missing)),
            SandboxError::Template(_)
        ));

        // A refusal is returned as is.
        match to(
            400,
            r#"{"error":{"code":"sandbox_timeout_invalid","message":"would exceed"}}"#,
        ) {
            SandboxError::Backend { backend, message } => {
                assert_eq!(backend, "vercel");
                assert!(
                    message.contains("sandbox_timeout_invalid") && message.contains("would exceed")
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            to(
                404,
                r#"{"error":{"code":"not_found","message":"Vercel Sandbox not found."}}"#
            ),
            SandboxError::NotFound { .. }
        ));
        assert!(matches!(
            SandboxError::from(VercelError::Transport {
                op: "create",
                detail: "connection refused".into()
            }),
            SandboxError::Unavailable(_)
        ));
        assert!(matches!(
            SandboxError::from(VercelError::Credentials("no token".into())),
            SandboxError::InvalidConfig(_)
        ));
    }

    #[test]
    fn scrub_removes_a_secret_from_every_field() {
        let mut e = api(
            400,
            r#"{"error":{"code":"bad_request","message":"got Bearer s3cr3t","stderr":"tar: s3cr3t"}}"#,
        );
        e.scrub("s3cr3t");
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(shown.contains("[redacted]"));
    }
}
