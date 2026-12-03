//! The retry policy every client shares: how many attempts, how long to wait, and how a
//! retry is announced.

use std::time::Duration;

use super::{EventSink, LlmError, LlmEvent};

pub const MAX_ATTEMPTS: u32 = 6;

/// Exponential backoff: 1, 2, 4, 8, 16 s (+ up to 25% jitter), capped at 60 s.
#[must_use]
pub fn backoff(attempt: u32) -> Duration {
    let base = 2f64.powi(attempt.saturating_sub(1).min(6) as i32).min(60.0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let jitter = f64::from(nanos % 1000) / 1000.0 * 0.25 * base;
    Duration::from_secs_f64(base + jitter)
}

/// After attempt number `attempt` (from 1) failed with `e`: when it may be retried,
/// announce the retry with [`LlmEvent::Retry`] (the attempt's partial output is void), wait
/// (`Retry-After` when the server gave one, else [`backoff`]) and return `Ok`; otherwise
/// return the error.
pub async fn pause_or_fail(
    e: LlmError,
    attempt: u32,
    sink: &mut dyn EventSink,
) -> Result<(), LlmError> {
    if !(e.is_retryable() && attempt < MAX_ATTEMPTS) {
        return Err(e);
    }
    let wait = e.retry_after().unwrap_or_else(|| backoff(attempt));
    sink.on_event(LlmEvent::Retry {
        attempt,
        wait,
        reason: e.to_string(),
    });
    tokio::time::sleep(wait).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::NoopSink;

    #[test]
    fn backoff_grows_and_caps() {
        assert!(backoff(1) >= Duration::from_secs(1) && backoff(1) < Duration::from_secs(2));
        assert!(backoff(3) >= Duration::from_secs(4));
        assert!(backoff(20) <= Duration::from_secs(75));
    }

    #[tokio::test]
    async fn only_retryable_errors_within_the_budget_pause() {
        let rate = || LlmError::Api {
            status: 429,
            kind: "rate_limit_error".into(),
            message: "slow".into(),
            retry_after: Some(Duration::ZERO),
        };
        #[derive(Default)]
        struct Rec(Vec<(u32, Duration)>);
        impl EventSink for Rec {
            fn on_event(&mut self, ev: LlmEvent) {
                if let LlmEvent::Retry { attempt, wait, .. } = ev {
                    self.0.push((attempt, wait));
                }
            }
        }
        let mut rec = Rec::default();
        pause_or_fail(rate(), 1, &mut rec).await.unwrap();
        assert_eq!(rec.0, [(1, Duration::ZERO)]);
        // The last attempt's error is the result.
        assert!(pause_or_fail(rate(), MAX_ATTEMPTS, &mut rec).await.is_err());
        let e = pause_or_fail(LlmError::Config("no".into()), 1, &mut NoopSink).await;
        assert!(matches!(e, Err(LlmError::Config(_))));
        assert_eq!(rec.0.len(), 1);
    }
}
