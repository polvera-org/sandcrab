//! What one prompt may spend, and when a turn is going in circles.
//!
//! A prompt is bounded by the number of model requests ([`EngineConfig::max_turns`]) and by
//! the [`Budget`] here: retries, wall time, tokens, cost. [`TurnGuard`] keeps the count for
//! the running turn and also watches for a loop: the same tool calls with the same input
//! and the same results, round after round.
//!
//! Defaults are chosen so that a legitimate long task is never stopped by them: only the
//! retry cap and the loop detector are on, and both stop turns that are not getting
//! anywhere. Wall time, tokens and cost are unlimited unless the operator sets them.
//!
//! [`EngineConfig::max_turns`]: super::EngineConfig::max_turns

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cost::UsageTotals;
use crate::llm::Usage;
use crate::tools::ToolOutcome;

/// Retries of model requests one prompt may use. Each request is retried up to five times
/// by its client; this bounds the sum, so a provider that keeps failing ends the turn after
/// minutes, not after `max_turns` times five retries.
pub const DEFAULT_MAX_RETRIES: u32 = 20;
/// Identical rounds in a row after which a turn is stopped as a loop.
pub const DEFAULT_LOOP_LIMIT: u32 = 8;

/// What one prompt may spend. `None` / `0`: no cap.
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    /// Retries of model requests, summed over the prompt. `0`: no cap.
    pub max_retries: u32,
    /// Wall time, checked before each model request (a request or a tool call that is
    /// running is not cut short by it).
    pub max_wall: Option<Duration>,
    /// Tokens billed for the prompt: prompt tokens of every request (cached ones included)
    /// plus output tokens. Checked before each model request.
    pub max_tokens: Option<u64>,
    /// US dollars, where the cost is known (the server reports it, or the model has a list
    /// price). Checked before each model request.
    pub max_cost_usd: Option<f64>,
    /// Stop when the same tool calls returned the same results this many rounds in a row,
    /// with no message of the user between them. `0`: no loop detection.
    pub loop_limit: u32,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            max_wall: None,
            max_tokens: None,
            max_cost_usd: None,
            loop_limit: DEFAULT_LOOP_LIMIT,
        }
    }
}

/// Which cap of a [`Budget`] ended a turn. The text is the start of the message of
/// [`TurnOutcome::BudgetExceeded`](super::TurnOutcome::BudgetExceeded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Retries,
    WallTime,
    Tokens,
    Cost,
}

impl Limit {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retries => "retries",
            Self::WallTime => "wall_time",
            Self::Tokens => "tokens",
            Self::Cost => "cost",
        }
    }
}

/// The limit a [`TurnOutcome::BudgetExceeded`](super::TurnOutcome::BudgetExceeded) message
/// names (`"<limit>: <detail>"`), for front ends that report it as a field.
#[must_use]
pub fn limit_of(message: &str) -> Option<&str> {
    let (limit, _) = message.split_once(": ")?;
    ["retries", "wall_time", "tokens", "cost"]
        .contains(&limit)
        .then_some(limit)
}

fn hash_value(v: &Value, h: &mut DefaultHasher) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Number(n) => {
            2u8.hash(h);
            n.hash(h);
        }
        Value::String(s) => (3u8, s).hash(h),
        Value::Array(a) => {
            (4u8, a.len()).hash(h);
            for x in a {
                hash_value(x, h);
            }
        }
        Value::Object(o) => {
            (5u8, o.len()).hash(h);
            for (k, x) in o {
                k.hash(h);
                hash_value(x, h);
            }
        }
    }
}

/// The count of one running turn against its [`Budget`].
#[derive(Debug)]
pub(crate) struct TurnGuard {
    started: Instant,
    retries: u32,
    /// Usage of the turn, per served model.
    usage: UsageTotals,
    /// The last round of tool calls, and how many rounds in a row were that round.
    last_round: Option<u64>,
    repeats: u32,
}

impl TurnGuard {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            retries: 0,
            usage: UsageTotals::default(),
            last_round: None,
            repeats: 0,
        }
    }

    /// A model response arrived (a compaction's summary included).
    pub(crate) fn spent(&mut self, model: &str, usage: &Usage) {
        self.usage.add(model, usage);
    }

    /// A model request is retried. `Some`: that was one retry too many.
    pub(crate) fn retried(&mut self, budget: &Budget) -> Option<String> {
        self.retries += 1;
        (budget.max_retries > 0 && self.retries > budget.max_retries).then(|| {
            format!(
                "{}: the model requests of this prompt were retried {} times (the cap is {}); \
                 the provider keeps failing",
                Limit::Retries.as_str(),
                self.retries - 1,
                budget.max_retries
            )
        })
    }

    /// Before a model request: `Some` when a cap is used up.
    pub(crate) fn exceeded(&self, budget: &Budget) -> Option<String> {
        if let Some(max) = budget.max_wall
            && self.started.elapsed() >= max
        {
            return Some(format!(
                "{}: this prompt has run for {} s (the cap is {} s)",
                Limit::WallTime.as_str(),
                self.started.elapsed().as_secs(),
                max.as_secs()
            ));
        }
        let t = self.usage.total();
        let tokens = t.prompt_tokens() + t.output_tokens;
        if let Some(max) = budget.max_tokens
            && tokens >= max
        {
            return Some(format!(
                "{}: this prompt has used {tokens} tokens (the cap is {max})",
                Limit::Tokens.as_str()
            ));
        }
        if let Some(max) = budget.max_cost_usd {
            let (usd, _) = self.usage.cost();
            if usd >= max {
                return Some(format!(
                    "{}: this prompt has cost ${usd:.2} (the cap is ${max:.2})",
                    Limit::Cost.as_str()
                ));
            }
        }
        None
    }

    /// Is there a cost cap that cannot be enforced, because a model the turn used has no
    /// known price? Its name.
    pub(crate) fn unpriced(&self, budget: &Budget) -> Option<String> {
        budget.max_cost_usd?;
        self.usage
            .by_model
            .iter()
            .find(|(m, u)| crate::cost::cost(m, u).is_none())
            .map(|(m, _)| m.clone())
    }

    /// The user sent a message into the turn: a round repeated after it is a new start,
    /// not one more of the same.
    pub(crate) fn redirected(&mut self) {
        self.last_round = None;
    }

    /// A round of tool calls finished. `Some` when it was the same round as the ones
    /// before it, [`Budget::loop_limit`] times in a row: same tools, same inputs, same
    /// results. A model that repeats a call and gets something new each time (a build log
    /// that grows, a poll whose answer changes) is not in a loop.
    pub(crate) fn round(
        &mut self,
        budget: &Budget,
        results: &[impl AsRef<ToolOutcome>],
    ) -> Option<String> {
        if budget.loop_limit == 0 || results.is_empty() {
            return None;
        }
        let mut h = DefaultHasher::new();
        for r in results {
            let r = r.as_ref();
            r.name.hash(&mut h);
            hash_value(&r.input, &mut h);
            hash_value(&r.output, &mut h);
            r.image.is_some().hash(&mut h);
        }
        let round = h.finish();
        if self.last_round == Some(round) {
            self.repeats += 1;
        } else {
            self.last_round = Some(round);
            self.repeats = 1;
        }
        (self.repeats >= budget.loop_limit).then(|| {
            let names: Vec<&str> = results.iter().map(|r| r.as_ref().name.as_str()).collect();
            format!(
                "the same tool call ({}) with the same input returned the same result {} times \
                 in a row",
                names.join(", "),
                self.repeats
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    fn outcome(name: &str, input: Value, output: Value) -> Arc<ToolOutcome> {
        Arc::new(ToolOutcome::from_dispatch(
            "id",
            name,
            input,
            Ok(output),
            Duration::ZERO,
        ))
    }

    #[test]
    fn a_loop_is_the_same_round_with_the_same_results_in_a_row() {
        let b = Budget {
            loop_limit: 3,
            ..Budget::default()
        };
        let fail = || {
            vec![outcome(
                "bash",
                json!({"command": "make"}),
                json!({"exit_code": 2}),
            )]
        };
        let mut g = TurnGuard::new();
        assert_eq!(g.round(&b, &fail()), None);
        assert_eq!(g.round(&b, &fail()), None);
        let stop = g.round(&b, &fail()).unwrap();
        assert!(
            stop.contains("(bash)") && stop.contains("3 times in a row"),
            "{stop}"
        );

        // Another result, another input or another call in between starts the count again.
        let mut g = TurnGuard::new();
        for _ in 0..2 {
            assert_eq!(g.round(&b, &fail()), None);
        }
        let other = vec![outcome(
            "bash",
            json!({"command": "make"}),
            json!({"exit_code": 0}),
        )];
        assert_eq!(g.round(&b, &other), None);
        for _ in 0..2 {
            assert_eq!(g.round(&b, &fail()), None);
        }
        let edit = vec![outcome(
            "file_edit",
            json!({"path": "a"}),
            json!({"replacements": 1}),
        )];
        assert_eq!(g.round(&b, &edit), None);
        assert_eq!(g.round(&b, &fail()), None);
        // Off: never.
        let off = Budget {
            loop_limit: 0,
            ..Budget::default()
        };
        let mut g = TurnGuard::new();
        for _ in 0..50 {
            assert_eq!(g.round(&off, &fail()), None);
        }
    }

    #[test]
    fn caps_are_off_by_default_and_name_the_limit_when_set() {
        let u = Usage {
            input_tokens: 400_000,
            output_tokens: 100_000,
            cache_read_input_tokens: 500_000,
            ..Usage::default()
        };
        let mut g = TurnGuard::new();
        g.spent("claude-sonnet-5-5", &u);
        // The defaults stop nothing a long task does.
        let d = Budget::default();
        assert_eq!(g.exceeded(&d), None);
        assert_eq!((d.max_retries, d.loop_limit), (20, 8));
        for _ in 0..20 {
            assert_eq!(g.retried(&d), None);
        }
        let m = g.retried(&d).unwrap();
        assert_eq!(limit_of(&m), Some("retries"));

        let tokens = Budget {
            max_tokens: Some(1_000_000),
            ..Budget::default()
        };
        let m = g.exceeded(&tokens).unwrap();
        assert_eq!(limit_of(&m), Some("tokens"));
        assert!(m.contains("1000000 tokens"), "{m}");
        // 0.4 M in at $2, 0.1 M out at $10, 0.5 M read at $0.10: $1.85.
        let cost = |usd| Budget {
            max_cost_usd: Some(usd),
            ..Budget::default()
        };
        assert_eq!(g.exceeded(&cost(2.0)), None);
        let m = g.exceeded(&cost(1.5)).unwrap();
        assert_eq!(limit_of(&m), Some("cost"));
        assert!(m.contains("$1.85") && m.contains("$1.50"), "{m}");
        let wall = Budget {
            max_wall: Some(Duration::ZERO),
            ..Budget::default()
        };
        assert_eq!(limit_of(&g.exceeded(&wall).unwrap()), Some("wall_time"));
        // A cost cap on a model without a price cannot be enforced, and that is said.
        assert_eq!(g.unpriced(&cost(1.0)), None);
        g.spent("vendor/unknown", &u);
        assert_eq!(g.unpriced(&cost(1.0)).as_deref(), Some("vendor/unknown"));
        assert_eq!(g.unpriced(&d), None);
        assert_eq!(limit_of("something else: x"), None);
    }
}
