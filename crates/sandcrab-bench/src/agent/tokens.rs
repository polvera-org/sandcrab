//! Token counts with a local tokenizer: OpenAI's `o200k_base` (the encoding of GPT-4o,
//! GPT-4.1, the o-series and GPT-5), through `tiktoken-rs`. No provider is called.
//!
//! A request is counted as its parts, so that the share a provider could serve from its
//! prompt cache adds up: the system text, the tool definitions as compact JSON, and each
//! message as compact JSON. Providers render tool schemas and message framing in their own
//! formats, so the JSON parts are close to, not equal to, what a provider bills.

use std::sync::OnceLock;

use serde::Serialize;
use serde_json::Value;
use tiktoken_rs::CoreBPE;

/// The tokenizer's name as recorded in results.
pub const TOKENIZER: &str =
    "o200k_base (OpenAI GPT-4o / GPT-4.1 / o-series / GPT-5), tiktoken-rs 0.12";

fn bpe() -> &'static CoreBPE {
    static BPE: OnceLock<CoreBPE> = OnceLock::new();
    BPE.get_or_init(|| tiktoken_rs::o200k_base().expect("o200k_base is built into tiktoken-rs"))
}

/// Tokens of `text`, special-token text counted as plain text.
#[must_use]
pub fn count(text: &str) -> u64 {
    bpe().encode_ordinary(text).len() as u64
}

/// Tokens of `v` as compact JSON.
#[must_use]
pub fn count_json(v: &Value) -> u64 {
    count(&v.to_string())
}

/// The text of an Anthropic `system` field: a string, or text blocks.
#[must_use]
pub fn system_text(system: &Value) -> String {
    match system {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// One Anthropic Messages request, counted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counted {
    pub system_bytes: u64,
    pub system_tokens: u64,
    pub tools: u64,
    pub tools_bytes: u64,
    pub tools_tokens: u64,
    /// Tokens of each message, in order.
    pub messages: Vec<u64>,
    /// Bytes of the whole body as received.
    pub body_bytes: u64,
}

impl Counted {
    #[must_use]
    pub fn of(body: &Value, body_bytes: usize) -> Self {
        let system = system_text(&body["system"]);
        let tools = body
            .get("tools")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()));
        let tools_json = tools.to_string();
        Self {
            system_bytes: system.len() as u64,
            system_tokens: count(&system),
            tools: tools.as_array().map_or(0, Vec::len) as u64,
            tools_bytes: tools_json.len() as u64,
            tools_tokens: count(&tools_json),
            messages: body["messages"]
                .as_array()
                .map(|ms| ms.iter().map(count_json).collect())
                .unwrap_or_default(),
            body_bytes: body_bytes as u64,
        }
    }

    /// System prompt plus tool definitions: what every request starts with.
    #[must_use]
    pub fn prefix_tokens(&self) -> u64 {
        self.system_tokens + self.tools_tokens
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        self.prefix_tokens() + self.messages.iter().sum::<u64>()
    }

    /// Tokens of the prefix plus the first `n` messages.
    #[must_use]
    pub fn through(&self, n: usize) -> u64 {
        self.prefix_tokens() + self.messages.iter().take(n).sum::<u64>()
    }
}

/// How many leading messages two requests share, when their system and tools are equal
/// (else 0, and the prefix itself is not shared either: see [`cached_estimate`]).
#[must_use]
pub fn shared_messages(prev: &Value, next: &Value) -> Option<usize> {
    if prev["system"] != next["system"] || prev["tools"] != next["tools"] {
        return None;
    }
    let (a, b) = (
        prev["messages"].as_array().map_or(&[][..], Vec::as_slice),
        next["messages"].as_array().map_or(&[][..], Vec::as_slice),
    );
    Some(a.iter().zip(b).take_while(|(x, y)| x == y).count())
}

/// Tokens of `next` a provider's prompt cache could serve: the part identical to the
/// previous request (system, tools and the shared leading messages). An estimate: real
/// caches work on breakpoints and minimum lengths.
#[must_use]
pub fn cached_estimate(prev: Option<&Value>, next: &Value, counted: &Counted) -> u64 {
    match prev.and_then(|p| shared_messages(p, next)) {
        Some(n) => counted.through(n),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn counts_like_o200k_base() {
        // Reference counts from OpenAI's tiktoken (o200k_base).
        assert_eq!(count("hello world"), 2);
        assert_eq!(count(""), 0);
        assert!(count("fn main() { println!(\"hi\"); }") > 5);
    }

    #[test]
    fn counts_the_parts_of_a_request() {
        let body = json!({
            "system": [{"type": "text", "text": "You are a bench."}],
            "tools": [{"name": "bash", "description": "Run a command.", "input_schema": {}}],
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
            ],
        });
        let c = Counted::of(&body, 123);
        assert_eq!(c.system_bytes, "You are a bench.".len() as u64);
        assert_eq!(c.tools, 1);
        assert_eq!(c.messages.len(), 2);
        assert_eq!(c.body_bytes, 123);
        assert_eq!(c.total(), c.through(2));
        assert!(c.through(1) < c.total());
    }

    #[test]
    fn the_cache_estimate_is_the_shared_prefix() {
        let a =
            json!({"system": "s", "tools": [], "messages": [{"role": "user", "content": "one"}]});
        let b = json!({"system": "s", "tools": [], "messages": [
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "two"},
        ]});
        let cb = Counted::of(&b, 0);
        assert_eq!(shared_messages(&a, &b), Some(1));
        assert_eq!(cached_estimate(Some(&a), &b, &cb), cb.through(1));
        assert_eq!(cached_estimate(None, &b, &cb), 0);
        let other = json!({"system": "t", "tools": [], "messages": []});
        assert_eq!(cached_estimate(Some(&other), &b, &cb), 0);
    }
}
