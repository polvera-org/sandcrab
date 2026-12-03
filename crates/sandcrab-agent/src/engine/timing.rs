//! Timing marks of a turn. Always recorded: a mark is one `Instant::now()` and one integer.
//!
//! All `*_us` fields are microseconds. Marks inside a turn are offsets from the moment the
//! engine accepted the prompt (`submit`).

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub(crate) fn us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// One tool call of a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTiming {
    pub id: String,
    pub name: String,
    /// When the model finished streaming this call's block (`None`: the provider did not
    /// say). A tool may start from here on once early dispatch exists.
    pub block_stop_us: Option<u64>,
    /// Dispatch to the tool executor.
    pub start_us: u64,
    /// Result ready (media attached).
    pub end_us: u64,
}

impl ToolTiming {
    /// The tool round trip: dispatch to result.
    #[must_use]
    pub fn round_trip_us(&self) -> u64 {
        self.end_us.saturating_sub(self.start_us)
    }
}

/// One model request and the tool calls it asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTimings {
    pub step: u32,
    pub start_us: u64,
    /// The request was encoded and handed to the transport (first attempt).
    pub request_sent_us: Option<u64>,
    /// First response byte (last attempt).
    pub first_byte_us: Option<u64>,
    /// First decoded event of the response reached the engine (last attempt). The content
    /// may start later: from the first byte to here is the harness, from here to the first
    /// token is the model.
    pub first_event_us: Option<u64>,
    /// First block start or delta (last attempt).
    pub first_token_us: Option<u64>,
    /// The complete message arrived.
    pub message_stop_us: Option<u64>,
    /// Requests sent again after a failed attempt.
    pub retries: u32,
    /// Time the first tool call of the session waited for the sandbox to be ready.
    pub sandbox_wait_us: u64,
    /// Calls that were dispatched, in call order.
    pub tools: Vec<ToolTiming>,
    /// Time spent compacting the conversation in this step (the model request that writes
    /// the summary, mostly): before the step's request, or after a "context too long"
    /// answer. Model time of its own kind, not harness overhead.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compaction_us: u64,
    pub end_us: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl StepTimings {
    /// An event of the response arrived at `now`; `token`: it carries content.
    pub(crate) fn mark_event(&mut self, now: u64, token: bool) {
        self.first_event_us.get_or_insert(now);
        if token {
            self.first_token_us.get_or_insert(now);
        }
    }

    /// The marks of an attempt that failed and is retried go with its output.
    pub(crate) fn void_attempt(&mut self) {
        self.retries += 1;
        self.first_byte_us = None;
        self.first_event_us = None;
        self.first_token_us = None;
    }

    /// Wall time of the step.
    #[must_use]
    pub fn wall_us(&self) -> u64 {
        self.end_us.saturating_sub(self.start_us)
    }

    /// Request handed to the transport until the complete message (retries and their
    /// waits included). A request that failed or was cancelled counts until the step ended.
    #[must_use]
    pub fn model_us(&self) -> u64 {
        match self.request_sent_us {
            Some(sent) => self
                .message_stop_us
                .unwrap_or(self.end_us)
                .saturating_sub(sent),
            None => 0,
        }
    }

    /// Wall time of the tool calls: first dispatch to last result (they run concurrently).
    #[must_use]
    pub fn tools_us(&self) -> u64 {
        let start = self.tools.iter().map(|t| t.start_us).min();
        let end = self.tools.iter().map(|t| t.end_us).max();
        match (start, end) {
            (Some(s), Some(e)) => e.saturating_sub(s),
            _ => 0,
        }
    }

    /// Harness overhead: wall time minus model time, tool time, the wait for the sandbox
    /// and a compaction. What is left is ours: building the request, bookkeeping, events.
    #[must_use]
    pub fn overhead_us(&self) -> u64 {
        self.wall_us()
            .saturating_sub(self.model_us())
            .saturating_sub(self.tools_us())
            .saturating_sub(self.sandbox_wait_us)
            .saturating_sub(self.compaction_us)
    }
}

/// The marks of one user turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTimings {
    pub total_us: u64,
    pub steps: Vec<StepTimings>,
}

impl TurnTimings {
    /// Prompt accepted to the first token of the first step, model latency included.
    #[must_use]
    pub fn first_token_us(&self) -> Option<u64> {
        self.steps.first().and_then(|s| s.first_token_us)
    }

    /// The harness part of time to first token: prompt accepted to request handed to the
    /// transport, plus first byte received to first event emitted.
    #[must_use]
    pub fn harness_first_token_us(&self) -> Option<u64> {
        let s = self.steps.first()?;
        let sent = s.request_sent_us?;
        let tail = match (s.first_byte_us, s.first_event_us) {
            (Some(b), Some(e)) => e.saturating_sub(b),
            _ => 0,
        };
        Some(sent + tail)
    }

    /// The model part of time to first token: everything that is not the harness part
    /// (request in flight until the first byte, then the first event until the first token).
    #[must_use]
    pub fn model_first_token_us(&self) -> Option<u64> {
        Some(
            self.first_token_us()?
                .saturating_sub(self.harness_first_token_us()?),
        )
    }

    /// Harness overhead summed over the steps.
    #[must_use]
    pub fn overhead_us(&self) -> u64 {
        self.steps.iter().map(StepTimings::overhead_us).sum()
    }

    /// Time spent compacting the conversation, summed over the steps.
    #[must_use]
    pub fn compaction_us(&self) -> u64 {
        self.steps.iter().map(|s| s.compaction_us).sum()
    }

    /// Every tool call of the turn.
    pub fn tools(&self) -> impl Iterator<Item = &ToolTiming> {
        self.steps.iter().flat_map(|s| s.tools.iter())
    }
}

/// Offsets from one instant.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clock(Instant);

impl Clock {
    pub(crate) fn start() -> Self {
        Self(Instant::now())
    }

    pub(crate) fn now(&self) -> u64 {
        us(self.0.elapsed())
    }

    pub(crate) fn at(&self, t: Instant) -> u64 {
        us(t.saturating_duration_since(self.0))
    }
}

/// `1.2 s`, `340 ms`, `0.41 ms`.
#[must_use]
pub fn human_us(us: u64) -> String {
    let ms = us as f64 / 1000.0;
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overhead_is_what_model_tools_and_sandbox_do_not_explain() {
        let tool = |start_us, end_us| ToolTiming {
            id: "t".into(),
            name: "bash".into(),
            block_stop_us: None,
            start_us,
            end_us,
        };
        let s = StepTimings {
            step: 1,
            start_us: 1_000,
            request_sent_us: Some(1_200),
            first_byte_us: Some(40_000),
            first_event_us: Some(40_100),
            // the model's first content comes 15 ms after its first event
            first_token_us: Some(55_100),
            message_stop_us: Some(90_000),
            sandbox_wait_us: 5_000,
            // two concurrent calls: 95.1 ms .. 99 ms
            tools: vec![tool(95_100, 97_000), tool(95_200, 99_000)],
            end_us: 99_400,
            ..StepTimings::default()
        };
        assert_eq!(s.wall_us(), 98_400);
        assert_eq!(s.model_us(), 88_800);
        assert_eq!(s.tools_us(), 3_900);
        assert_eq!(s.overhead_us(), 98_400 - 88_800 - 3_900 - 5_000);
        assert_eq!(s.tools[1].round_trip_us(), 3_800);

        let t = TurnTimings {
            total_us: 99_400,
            steps: vec![s],
        };
        assert_eq!(t.first_token_us(), Some(55_100));
        assert_eq!(t.harness_first_token_us(), Some(1_200 + 100));
        assert_eq!(t.model_first_token_us(), Some(38_800 + 15_000));
        assert_eq!(t.overhead_us(), 700);
        // A compaction has its own bucket: its time is not harness overhead.
        let mut c = t.steps[0].clone();
        c.end_us += 8_160_000;
        c.compaction_us = 8_160_000;
        assert_eq!(c.overhead_us(), 700);
        let t = TurnTimings {
            total_us: 0,
            steps: vec![c],
        };
        assert_eq!((t.overhead_us(), t.compaction_us()), (700, 8_160_000));
        assert_eq!(t.tools().count(), 2);

        // A cancelled request has no message stop: the model owns the rest of the step.
        let cut = StepTimings {
            start_us: 0,
            request_sent_us: Some(100),
            end_us: 5_000,
            ..StepTimings::default()
        };
        assert_eq!(cut.model_us(), 4_900);
        assert_eq!(cut.overhead_us(), 100);
        assert_eq!(StepTimings::default().overhead_us(), 0);
    }

    #[test]
    fn human_units() {
        assert_eq!(human_us(410), "0.41 ms");
        assert_eq!(human_us(340_000), "340 ms");
        assert_eq!(human_us(1_234_000), "1.23 s");
    }
}
