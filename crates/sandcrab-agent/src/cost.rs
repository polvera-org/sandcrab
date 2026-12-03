//! Token usage totals and a rough USD cost estimate (Anthropic list prices).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::llm::Usage;

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// 5-minute cache writes.
    pub cache_write: f64,
    pub cache_read: f64,
}

/// List prices (first-party API, as of late 2026). `None` for unknown models.
#[must_use]
pub fn price_for(model: &str) -> Option<Price> {
    let p = |input: f64, output: f64, cache_read: f64| Price {
        input,
        output,
        cache_write: input * 1.25,
        cache_read,
    };
    Some(match model {
        m if m.starts_with("claude-sonnet-5-5") => p(2.0, 10.0, 0.10),
        m if m.starts_with("claude-sonnet-5") => p(2.0, 10.0, 0.20),
        m if m.starts_with("claude-sonnet-4") => p(3.0, 15.0, 0.30),
        m if m.starts_with("claude-opus-5-5") => p(4.0, 20.0, 0.20),
        m if m.starts_with("claude-opus-5") || m.starts_with("claude-opus-4") => p(5.0, 25.0, 0.50),
        m if m.starts_with("claude-haiku-5-5") => p(0.10, 0.50, 0.01),
        m if m.starts_with("claude-haiku-4-5") => p(1.0, 5.0, 0.10),
        m if m.starts_with("claude-fable-5-2") || m.starts_with("claude-mythos-5-2") => {
            p(8.0, 40.0, 0.20)
        }
        m if m.starts_with("claude-fable-5") || m.starts_with("claude-mythos-5") => {
            p(10.0, 50.0, 1.0)
        }
        _ => return None,
    })
}

#[must_use]
pub fn cost(model: &str, u: &Usage) -> Option<f64> {
    // What the server charged beats what a price table predicts.
    if let Some(n) = u.cost_nanousd {
        #[allow(clippy::cast_precision_loss)]
        return Some(n as f64 / 1e9);
    }
    let p = price_for(model)?;
    let m = 1_000_000.0;
    #[allow(clippy::cast_precision_loss)]
    Some(
        (u.input_tokens as f64 * p.input
            + u.output_tokens as f64 * p.output
            + u.cache_creation_input_tokens as f64 * p.cache_write
            + u.cache_read_input_tokens as f64 * p.cache_read)
            / m,
    )
}

/// Usage per served model (a refusal fallback can switch models mid-session).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    #[serde(default)]
    pub by_model: BTreeMap<String, Usage>,
    #[serde(default)]
    pub requests: u64,
    /// The part of `by_model` that came from responses whose cost the server reported
    /// (`cost_nanousd`). The rest of a model's usage has no reported cost and is priced
    /// from the list, so a model that was served both ways is not under-counted. Empty for
    /// providers that never report a cost.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub billed: BTreeMap<String, Usage>,
}

impl UsageTotals {
    pub fn add(&mut self, model: &str, u: &Usage) {
        self.requests += 1;
        self.by_model.entry(model.to_owned()).or_default().add(u);
        if u.cost_nanousd.is_some() {
            self.billed.entry(model.to_owned()).or_default().add(u);
        }
    }

    /// The usage of `model` that no server-reported cost covers.
    fn unbilled(&self, model: &str, all: &Usage) -> Usage {
        let Some(b) = self.billed.get(model) else {
            // Totals from before `billed` existed: a reported cost stood for everything.
            return if all.cost_nanousd.is_some() {
                Usage::default()
            } else {
                *all
            };
        };
        Usage {
            input_tokens: all.input_tokens.saturating_sub(b.input_tokens),
            output_tokens: all.output_tokens.saturating_sub(b.output_tokens),
            cache_creation_input_tokens: all
                .cache_creation_input_tokens
                .saturating_sub(b.cache_creation_input_tokens),
            cache_read_input_tokens: all
                .cache_read_input_tokens
                .saturating_sub(b.cache_read_input_tokens),
            cost_nanousd: None,
        }
    }

    #[must_use]
    pub fn total(&self) -> Usage {
        let mut t = Usage::default();
        for u in self.by_model.values() {
            t.add(u);
        }
        t
    }

    /// `(usd, everything priced)`: what the servers said they charged, plus the list
    /// price of the usage they reported no cost for. `false` when some of that usage is of
    /// a model without a list price (the amount is then a lower bound).
    ///
    /// Not in it, because no provider reports it: attempts that failed and were retried.
    #[must_use]
    pub fn cost(&self) -> (f64, bool) {
        let mut usd = 0.0;
        let mut known = true;
        for (m, u) in &self.by_model {
            #[allow(clippy::cast_precision_loss)]
            if let Some(n) = u.cost_nanousd {
                usd += n as f64 / 1e9;
            }
            let rest = self.unbilled(m, u);
            if rest.prompt_tokens() + rest.output_tokens == 0 {
                continue;
            }
            match cost(m, &rest) {
                Some(c) => usd += c,
                None => known = false,
            }
        }
        (usd, known)
    }

    /// `12 requests · in 1.2k (+340k cached, 20k written) · out 8.1k · ≈ $0.42`.
    #[must_use]
    pub fn summary(&self) -> String {
        let t = self.total();
        let (usd, known) = self.cost();
        let cost = if self.by_model.is_empty() {
            "$0.00".to_owned()
        } else if known {
            format!("≈ ${usd:.2}")
        } else {
            format!("≈ ${usd:.2} (some models unpriced)")
        };
        format!(
            "{} requests · in {} (+{} cache read, {} cache write) · out {} · {cost}",
            self.requests,
            human(t.input_tokens),
            human(t.cache_read_input_tokens),
            human(t.cache_creation_input_tokens),
            human(t.output_tokens),
        )
    }
}

#[must_use]
pub fn human(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let f = n as f64;
    if n >= 1_000_000 {
        format!("{:.1}M", f / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", f / 1e3)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N5: a model served both with and without a server-reported cost used to be counted
    /// at the reported cost alone; the unreported part is priced from the list.
    #[test]
    fn reported_cost_and_list_price_add_up_per_model() {
        let reported = Usage {
            input_tokens: 1_000_000,
            cost_nanousd: Some(500_000_000),
            ..Usage::default()
        };
        let plain = Usage {
            input_tokens: 1_000_000,
            ..Usage::default()
        };
        let mut t = UsageTotals::default();
        t.add("claude-sonnet-5-5", &reported);
        t.add("claude-sonnet-5-5", &plain);
        // $0.50 reported + 1 M input tokens at the list price of $2.
        let (usd, known) = t.cost();
        assert!((usd - 2.5).abs() < 1e-9, "{usd}");
        assert!(known);
        // A model without a list price: the reported part counts, the rest is unknown.
        let mut t = UsageTotals::default();
        t.add("vendor/unknown", &reported);
        assert_eq!(t.cost(), (0.5, true));
        t.add("vendor/unknown", &plain);
        assert_eq!(t.cost(), (0.5, false));
        // Totals stored before `billed` existed read as before, and round-trip.
        let old: UsageTotals = serde_json::from_value(serde_json::json!({
            "by_model": {"vendor/unknown": {"input_tokens": 9, "cost_nanousd": 500_000_000u64}},
            "requests": 2,
        }))
        .unwrap();
        assert_eq!(old.cost(), (0.5, true));
        let again: UsageTotals = serde_json::from_value(serde_json::to_value(&t).unwrap()).unwrap();
        assert_eq!(again, t);
        // No reported cost anywhere: nothing extra is stored.
        let mut t = UsageTotals::default();
        t.add("claude-sonnet-5-5", &plain);
        assert!(serde_json::to_value(&t).unwrap().get("billed").is_none());
        assert_eq!(t.cost(), (2.0, true));
    }

    #[test]
    fn sonnet_cost() {
        let u = Usage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_creation_input_tokens: 1_000_000,
            cache_read_input_tokens: 10_000_000,
            cost_nanousd: None,
        };
        // 2 + 1 + 2.5 + 1.0
        let c = cost("claude-sonnet-5-5", &u).unwrap();
        assert!((c - 6.5).abs() < 1e-9, "{c}");
        assert!(cost("fake-model", &u).is_none());
        // A cost reported by the server wins, also for a model without a price.
        let reported = Usage {
            cost_nanousd: Some(41_600),
            ..u
        };
        for model in ["claude-sonnet-5-5", "openai/gpt-5.4-nano"] {
            let c = cost(model, &reported).unwrap();
            assert!((c - 0.000_041_6).abs() < 1e-12, "{c}");
        }
        let mut sum = reported;
        sum.add(&reported);
        assert_eq!(sum.cost_nanousd, Some(83_200));
        let mut plain = u;
        plain.add(&u);
        assert_eq!(plain.cost_nanousd, None);
    }

    #[test]
    fn totals() {
        let mut t = UsageTotals::default();
        let u = Usage {
            input_tokens: 1500,
            output_tokens: 10,
            ..Usage::default()
        };
        t.add("claude-sonnet-5-5", &u);
        t.add("claude-sonnet-5-5", &u);
        assert_eq!(t.total().input_tokens, 3000);
        assert_eq!(t.requests, 2);
        assert!(t.cost().1);
        assert!(t.summary().contains("in 3.0k"), "{}", t.summary());
        t.add("mystery", &u);
        assert!(!t.cost().1);
        assert!(t.summary().contains("unpriced"));
        assert_eq!(human(999), "999");
        assert_eq!(human(2_500_000), "2.5M");
    }
}
