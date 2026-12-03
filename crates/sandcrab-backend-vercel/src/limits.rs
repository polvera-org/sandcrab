//! Rate limiters in front of the provider's control plane (design §5.7).
//!
//! | Limiter | In front of | When empty |
//! | --- | --- | --- |
//! | create | `create` | Refuses at once ([`VercelError::LocalLimit`]): nothing queues, as in the server |
//! | delete | `stop` and `delete` | Waits: a mass destroy drains through it |
//!
//! Both are token buckets. The provider's own answer also feeds them: a `429`, or an answer
//! whose `x-ratelimit-remaining` is 0, closes the bucket until the time the provider named.
//!
//! The delete numbers are the design's (15 per second against the provider's 20). The create
//! numbers are a choice, not a measurement: the provider's create bucket holds 20 calls and
//! refills within seconds, and what it really meters is vCPUs per minute by plan. An operator
//! on a small plan lowers them; the provider's `429` is the limit that counts.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::error::{Result, VercelError};

/// Limiter settings, `[vercel.limits]`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Creates that may go out back to back.
    pub create_burst: u32,
    /// Creates per second in the long run.
    pub create_per_sec: f64,
    /// Stops and deletes that may go out back to back.
    pub delete_burst: u32,
    /// Stops and deletes per second in the long run.
    pub delete_per_sec: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            create_burst: 20,
            create_per_sec: 2.0,
            delete_burst: 15,
            delete_per_sec: 15.0,
        }
    }
}

impl Limits {
    pub(crate) fn validate(&self) -> Result<()> {
        let ok = |burst: u32, rate: f64| burst >= 1 && rate.is_finite() && rate > 0.0;
        if !ok(self.create_burst, self.create_per_sec)
            || !ok(self.delete_burst, self.delete_per_sec)
        {
            return Err(VercelError::Config(
                "limits: every burst must be at least 1 and every rate above 0".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct State {
    tokens: f64,
    refilled: Instant,
    closed_until: Option<Instant>,
}

/// A token bucket: `burst` tokens at most, `per_sec` added per second.
#[derive(Debug)]
pub struct TokenBucket {
    burst: f64,
    per_sec: f64,
    state: Mutex<State>,
}

impl TokenBucket {
    /// A full bucket. `burst` is raised to 1 and a rate that is not positive to one per
    /// second, so a bucket can never be stuck; [`Limits::validate`] refuses such values first.
    #[must_use]
    pub fn new(burst: u32, per_sec: f64) -> Self {
        let burst = f64::from(burst.max(1));
        let per_sec = if per_sec.is_finite() && per_sec > 0.0 {
            per_sec
        } else {
            1.0
        };
        Self {
            burst,
            per_sec,
            state: Mutex::new(State {
                tokens: burst,
                refilled: Instant::now(),
                closed_until: None,
            }),
        }
    }

    /// The burst size.
    #[must_use]
    pub fn burst(&self) -> u64 {
        self.burst as u64
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take one token at `now`, or say how long until one is there.
    fn try_take_at(&self, now: Instant) -> std::result::Result<(), Duration> {
        let mut st = self.lock();
        if let Some(until) = st.closed_until {
            if now < until {
                return Err(until - now);
            }
            st.closed_until = None;
        }
        let elapsed = now.saturating_duration_since(st.refilled).as_secs_f64();
        st.tokens = (st.tokens + elapsed * self.per_sec).min(self.burst);
        st.refilled = st.refilled.max(now);
        if st.tokens >= 1.0 {
            st.tokens -= 1.0;
            Ok(())
        } else {
            let missing = 1.0 - st.tokens;
            Err(Duration::from_secs_f64(missing / self.per_sec).max(Duration::from_millis(1)))
        }
    }

    /// Take one token now, or say how long until one is there.
    pub fn try_take(&self) -> std::result::Result<(), Duration> {
        self.try_take_at(Instant::now())
    }

    /// Take one token, waiting for it.
    pub async fn take(&self) {
        while let Err(wait) = self.try_take() {
            tokio::time::sleep(wait).await;
        }
    }

    fn close_until(&self, until: Instant) {
        let mut st = self.lock();
        st.closed_until = Some(st.closed_until.map_or(until, |c| c.max(until)));
    }

    /// Hand out nothing for `wait`: the provider said this bucket is empty on its side.
    pub fn close_for(&self, wait: Duration) {
        self.close_until(Instant::now() + wait);
    }
}

/// The two limiters of one client.
#[derive(Debug)]
pub struct Limiters {
    pub(crate) create: TokenBucket,
    pub(crate) delete: TokenBucket,
}

impl Limiters {
    #[must_use]
    pub fn new(limits: &Limits) -> Self {
        Self {
            create: TokenBucket::new(limits.create_burst, limits.create_per_sec),
            delete: TokenBucket::new(limits.delete_burst, limits.delete_per_sec),
        }
    }

    /// A create slot, or the refusal. Never waits.
    pub(crate) fn create_slot(&self) -> Result<()> {
        self.create
            .try_take()
            .map_err(|retry_after| VercelError::LocalLimit {
                what: "create",
                limit: self.create.burst(),
                retry_after,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_refusal_then_refill() {
        let bucket = TokenBucket::new(3, 2.0);
        let t0 = Instant::now();
        for _ in 0..3 {
            assert!(bucket.try_take_at(t0).is_ok());
        }
        let wait = bucket.try_take_at(t0).unwrap_err();
        assert!(
            wait > Duration::from_millis(400) && wait <= Duration::from_millis(500),
            "{wait:?}"
        );
        // Half a second later one token is back, and only one.
        let t1 = t0 + Duration::from_millis(500);
        assert!(bucket.try_take_at(t1).is_ok());
        assert!(bucket.try_take_at(t1).is_err());
        // A long pause fills it to the burst, never beyond.
        let t2 = t1 + Duration::from_secs(3600);
        for _ in 0..3 {
            assert!(bucket.try_take_at(t2).is_ok());
        }
        assert!(bucket.try_take_at(t2).is_err());
    }

    #[test]
    fn a_closed_bucket_hands_out_nothing_until_it_reopens() {
        let bucket = TokenBucket::new(5, 5.0);
        let now = Instant::now();
        bucket.close_until(now + Duration::from_secs(4));
        // A shorter close never shortens a longer one.
        bucket.close_until(now + Duration::from_secs(1));
        let wait = bucket
            .try_take_at(now + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(wait, Duration::from_secs(3));
        assert!(bucket.try_take_at(now + Duration::from_secs(4)).is_ok());
    }

    #[test]
    fn create_slot_refuses_without_waiting() {
        let limiters = Limiters::new(&Limits {
            create_burst: 2,
            create_per_sec: 0.001,
            ..Limits::default()
        });
        assert!(limiters.create_slot().is_ok());
        assert!(limiters.create_slot().is_ok());
        match limiters.create_slot() {
            Err(VercelError::LocalLimit {
                what,
                limit,
                retry_after,
            }) => {
                assert_eq!(what, "create");
                assert_eq!(limit, 2);
                assert!(retry_after > Duration::from_secs(60));
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn take_waits_for_a_token() {
        let bucket = TokenBucket::new(1, 20.0);
        bucket.take().await;
        let start = Instant::now();
        bucket.take().await;
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(40), "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
    }

    #[test]
    fn defaults_are_the_designs_and_bad_values_are_refused() {
        let d = Limits::default();
        assert_eq!((d.delete_burst, d.delete_per_sec), (15, 15.0));
        assert!(d.validate().is_ok());
        for bad in [
            Limits {
                create_burst: 0,
                ..d
            },
            Limits {
                create_per_sec: 0.0,
                ..d
            },
            Limits {
                delete_per_sec: f64::NAN,
                ..d
            },
            Limits {
                delete_burst: 0,
                ..d
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
