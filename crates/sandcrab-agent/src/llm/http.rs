//! What the model clients share on the HTTP side: how a client is built (redirects, proxies)
//! and how much of an error answer is read.
//!
//! **Redirects are never followed.** A model request carries the key (as `x-api-key` or
//! `Authorization`) and the whole conversation. A redirect would send the conversation, and
//! on the Anthropic API the key too (reqwest strips `Authorization` on a cross-host hop, not
//! a custom header), to wherever a gateway or whoever answers for it points. A 3xx answer is
//! an HTTP error like any other.
//!
//! **Proxies: the environment's are honoured.** A host that lets this process reach the
//! model only through an egress proxy says so with `HTTPS_PROXY` / `HTTP_PROXY` /
//! `ALL_PROXY` (and `NO_PROXY`), upper or lower case. reqwest reads them without any cargo
//! feature (its `system-proxy` feature only adds the macOS and Windows system settings, and
//! `socks` adds `socks5://` proxies; neither is enabled, so a SOCKS proxy URL is not
//! supported). The MCP client is the opposite case and uses none: see `mcp::client`.

use std::time::Duration;

/// Most bytes of an error answer's body that are read.
pub const ERROR_BODY_MAX: usize = 64 * 1024;
/// Most characters of a server's error message that are kept.
pub const ERROR_MESSAGE_MAX: usize = 500;
/// Longest `Retry-After` that is honoured.
const RETRY_AFTER_MAX_SECS: f64 = 300.0;

/// The builder every model client starts from.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("sandcrab-agent/", env!("CARGO_PKG_VERSION")))
}

/// A `Retry-After` value in seconds, when it is one: finite, not negative, at most five
/// minutes. (`NaN` and `inf` parse as `f64`; a `Duration` cannot be made from them.)
#[must_use]
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let secs = value.trim().parse::<f64>().ok()?;
    if !secs.is_finite() {
        return None;
    }
    Some(Duration::from_secs_f64(
        secs.clamp(0.0, RETRY_AFTER_MAX_SECS),
    ))
}

/// The `Retry-After` header of an answer.
#[must_use]
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after)
}

/// The body of an error answer, at most [`ERROR_BODY_MAX`] bytes of it: the peer decides
/// how much it sends, this side decides how much it keeps.
pub async fn error_body(resp: &mut reqwest::Response) -> String {
    let mut bytes: Vec<u8> = Vec::new();
    while bytes.len() < ERROR_BODY_MAX {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = ERROR_BODY_MAX - bytes.len();
                bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `message` cut to [`ERROR_MESSAGE_MAX`] characters.
#[must_use]
pub fn cut_message(message: &str) -> String {
    message.chars().take(ERROR_MESSAGE_MAX).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_is_finite_and_bounded() {
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after(" 0.5 "), Some(Duration::from_millis(500)));
        assert_eq!(parse_retry_after("9999"), Some(Duration::from_secs(300)));
        assert_eq!(parse_retry_after("-3"), Some(Duration::ZERO));
        // These parse as `f64`; `Duration::from_secs_f64` panics on them.
        for bad in ["NaN", "nan", "inf", "-inf", "infinity"] {
            assert_eq!(parse_retry_after(bad), None, "{bad}");
        }
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn messages_are_cut() {
        assert_eq!(cut_message(&"é".repeat(2000)).chars().count(), 500);
        assert_eq!(cut_message("short"), "short");
    }
}
