//! The model's context window: how large it is, how full it is, and what keeps one tool
//! result from filling it.
//!
//! Nothing here calls a model. [`ContextConfig`] holds the numbers, [`Meter`] says how many
//! tokens the next request will carry, [`cap_result`] bounds a tool result. The compaction
//! that acts on them is in [`super::compact`] and in the turn loop.

use std::io;

use serde_json::{Value, json};

use crate::llm::Usage;

/// The window assumed for a model the provider says nothing about and that is not in
/// [`known_window`]: conservative, so that an
/// unknown model is compacted too early rather than too late. If it is still too large for
/// the model, the first "context too long" answer teaches the session a smaller one.
pub const DEFAULT_WINDOW: u64 = 128_000;
/// Tokens of the window left free for the model's answer.
pub const DEFAULT_RESERVE_OUTPUT: u64 = 20_000;
/// Compact when the conversation takes this share of the window (after the reserve).
/// Lower than the room tool results are sized to ([`ContextConfig::result_cap`]), so a
/// conversation reaches it with results still well above the floor.
pub const DEFAULT_COMPACT_AT_PCT: u8 = 40;
/// How much of the compaction threshold the messages kept verbatim may take.
pub const DEFAULT_KEEP_RECENT_PCT: u8 = 25;
/// The most bytes one tool result may put into the conversation.
pub const DEFAULT_MAX_RESULT_BYTES: usize = 96 * 1024;
/// No window is taken to be smaller than this.
pub const MIN_WINDOW: u64 = 8_000;
/// What an image block is counted as (the APIs bill about 1.5k tokens for a full-size one).
const IMAGE_TOKENS: u64 = 1_600;
/// Bytes of text per token, on the low side (JSON and code are denser than prose), so the
/// estimate errs towards "fuller".
pub(super) const BYTES_PER_TOKEN: u64 = 3;

/// The context window of `model` in tokens, for the model families this agent is run on.
/// A vendor prefix (`anthropic/claude-...`) is ignored. `None`: not known.
///
/// Claude models are listed with their standard 200k window. The others are conservative
/// figures for the family, not a catalogue: where one is wrong, `SANDCRAB_AGENT_CONTEXT_WINDOW`
/// (or [`ContextConfig::window`]) says what it is. A window the provider states
/// ([`crate::llm::LlmClient::context_window`], OpenCode Go's model list) comes first.
#[must_use]
pub fn known_window(model: &str) -> Option<u64> {
    let id = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let starts = |p: &str| id.starts_with(p);
    Some(if starts("claude-") {
        200_000
    } else if starts("gpt-5") {
        272_000
    } else if starts("gpt-4.1") || starts("o3") || starts("o4") {
        200_000
    } else if starts("gpt-4") || starts("deepseek") || starts("kimi") {
        128_000
    } else {
        return None;
    })
}

/// How the session treats the context window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextConfig {
    /// The window in tokens, when the operator says what it is (`SANDCRAB_AGENT_CONTEXT_WINDOW`);
    /// else what the provider states, else [`known_window`], else [`DEFAULT_WINDOW`].
    pub window: Option<u64>,
    /// Tokens of the window kept free for the answer.
    pub reserve_output: u64,
    /// Compact automatically when the conversation reaches this percentage of the window
    /// minus the reserve. `0`: never automatically (a "context too long" answer still
    /// compacts once).
    pub compaction_disabled: bool,
    pub compact_at_pct: u8,
    /// The most recent messages kept verbatim by a compaction may take this percentage of
    /// the compaction threshold.
    pub keep_recent_pct: u8,
    /// The most bytes one tool result may put into the conversation.
    pub max_result_bytes: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            window: None,
            reserve_output: DEFAULT_RESERVE_OUTPUT,
            compaction_disabled: false,
            compact_at_pct: DEFAULT_COMPACT_AT_PCT,
            keep_recent_pct: DEFAULT_KEEP_RECENT_PCT,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
        }
    }
}

impl ContextConfig {
    /// The window of `model`, when its provider states none.
    #[must_use]
    pub fn window_for(&self, model: &str) -> u64 {
        self.window_stated(model, None)
    }

    /// The window of `model`: the operator's, else `stated` (what the provider says the
    /// model has, [`crate::llm::LlmClient::context_window`]), else [`known_window`], else
    /// [`DEFAULT_WINDOW`].
    #[must_use]
    pub fn window_stated(&self, model: &str, stated: Option<u64>) -> u64 {
        self.window
            .or(stated.filter(|w| *w > 0))
            .or_else(|| known_window(model))
            .unwrap_or(DEFAULT_WINDOW)
            .max(MIN_WINDOW)
    }

    /// What the conversation may take of a `window` before the answer has no room: the
    /// window minus the reserve (which never takes more than half of it).
    #[must_use]
    pub fn usable(&self, window: u64) -> u64 {
        window - self.reserve_output.min(window / 2)
    }

    /// Tokens at which the conversation is compacted automatically; `None` when that is off.
    #[must_use]
    pub fn compact_at(&self, window: u64) -> Option<u64> {
        (!self.compaction_disabled && self.compact_at_pct > 0)
            .then(|| self.usable(window) * u64::from(self.compact_at_pct.min(100)) / 100)
    }

    /// Tokens the messages kept verbatim by a compaction may take.
    #[must_use]
    pub fn keep_tokens(&self, window: u64) -> u64 {
        let at = self
            .compact_at(window)
            .unwrap_or_else(|| self.usable(window) * u64::from(DEFAULT_COMPACT_AT_PCT) / 100);
        at * u64::from(self.keep_recent_pct.min(90)) / 100
    }

    /// The most bytes each of `calls` tool results of one response may take when the
    /// conversation already takes `used` tokens: together a twelfth of the room left in
    /// the usable window, shared evenly, never more than the configured cap and never less
    /// than [`MIN_RESULT_BYTES`]. So a late call cannot fill the window.
    ///
    /// The room is measured to the usable window, not to the compaction threshold: sized to
    /// the threshold, results shrink towards the floor as the conversation nears it, it
    /// creeps up without reaching it, and every later request resends that long history.
    #[must_use]
    pub fn result_cap(&self, window: u64, used: u64, calls: usize) -> usize {
        let remaining = self.usable(window).saturating_sub(used);
        let round = usize::try_from(
            (remaining / RESULT_REMAINING_DIVISOR).saturating_mul(RESULT_BYTES_PER_TOKEN),
        )
        .unwrap_or(usize::MAX);
        self.max_result_bytes
            .min(round / calls.max(1))
            .max(MIN_RESULT_BYTES)
    }
}

/// A tool result is never cut below this.
pub const MIN_RESULT_BYTES: usize = 2 * 1024;
/// Bytes per token of tool output when sizing a result: dense on purpose. Logs and numbers
/// take about 2.3 bytes a token, about 2.1 once JSON-escaped in a `tool_result` (see
/// `docs/bench/agent-baseline.md`). [`BYTES_PER_TOKEN`] stays the meter's figure.
const RESULT_BYTES_PER_TOKEN: u64 = 2;
/// One round of tool results may take this fraction (1/n) of the room left.
const RESULT_REMAINING_DIVISOR: u64 = 12;

/// How full the context window is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextUsage {
    /// Tokens the conversation takes: what the provider counted for the last request plus
    /// its answer, plus an estimate of what was added since.
    pub used: u64,
    /// The window in tokens.
    pub window: u64,
}

impl ContextUsage {
    /// `used` as a percentage of the window.
    #[must_use]
    pub fn percent(&self) -> u64 {
        (self.used * 100).checked_div(self.window).unwrap_or(0)
    }
}

/// A rough token count of a JSON value as a model would see it: text by its length, an
/// image as a fixed amount (its base64 is not text to the model).
#[must_use]
pub fn estimate_tokens(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.len() as u64 / BYTES_PER_TOKEN + 1,
        Value::Array(a) => a.iter().map(estimate_tokens).sum(),
        Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("image") => IMAGE_TOKENS,
        Value::Object(o) => o.values().map(estimate_tokens).sum::<u64>() + 2 * o.len() as u64,
        Value::Null | Value::Bool(_) | Value::Number(_) => 1,
    }
}

/// Tracks how many tokens the conversation takes, from what the provider reports.
///
/// The count of the last request is exact (the provider's own `usage`: prompt tokens of
/// every kind plus the answer). What was appended since (tool results, the next prompt) is
/// estimated from its size. Before the first answer, and after the history was rewritten
/// (a compaction, a rollback), everything is estimated.
#[derive(Debug, Default)]
pub(crate) struct Meter {
    /// `(messages the history had, tokens they took with the fixed prefix)`.
    anchor: Option<(usize, u64)>,
    /// Estimate of the system prompt and the tool definitions.
    fixed: u64,
    /// A smaller window a model turned out to have: `(model, tokens)`.
    learned: Option<(String, u64)>,
}

impl Meter {
    pub(crate) fn new(system: &str, tools: &[Value]) -> Self {
        Self {
            anchor: None,
            fixed: system.len() as u64 / BYTES_PER_TOKEN
                + tools.iter().map(estimate_tokens).sum::<u64>(),
            learned: None,
        }
    }

    /// A response arrived: `usage` covers the first `messages` messages of the history
    /// (the request, and the answer that was just appended).
    pub(crate) fn observe(&mut self, usage: &Usage, messages: usize) {
        // A server that reports no usage leaves the estimate in charge.
        if usage.prompt_tokens() > 0 {
            self.anchor = Some((messages, usage.prompt_tokens() + usage.output_tokens));
        }
    }

    /// The history was rewritten: the last count says nothing about it any more.
    pub(crate) fn forget(&mut self) {
        self.anchor = None;
    }

    /// Tokens the next request will carry.
    pub(crate) fn used(&self, messages: &[Value]) -> u64 {
        match self.anchor {
            Some((n, tokens)) if n <= messages.len() => {
                tokens + messages[n..].iter().map(estimate_tokens).sum::<u64>()
            }
            _ => self.estimate(messages),
        }
    }

    /// Estimate a candidate history independently of the last provider count.
    pub(crate) fn estimate(&self, messages: &[Value]) -> u64 {
        self.fixed + messages.iter().map(estimate_tokens).sum::<u64>()
    }

    /// The window of `model`: the configured, stated (`stated`, by the provider) or known
    /// one, or the smaller one this session learned from a "context too long" answer.
    pub(crate) fn window(&self, cfg: &ContextConfig, model: &str, stated: Option<u64>) -> u64 {
        let w = cfg.window_stated(model, stated);
        match &self.learned {
            Some((m, learned)) if m == model => w.min(*learned),
            _ => w,
        }
    }

    /// The provider refused a request of about `used` tokens as too long, although the
    /// window was believed to be larger: believe the provider from now on.
    pub(crate) fn learn_overflow(
        &mut self,
        cfg: &ContextConfig,
        model: &str,
        stated: Option<u64>,
        used: u64,
    ) {
        if used < self.window(cfg, model, stated) {
            self.learned = Some((model.to_owned(), used.max(MIN_WINDOW)));
        }
    }
}

struct Count(usize);

impl io::Write for Count {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The length of `v` as JSON text, without building the text.
#[must_use]
pub fn json_len(v: &Value) -> usize {
    let mut n = Count(0);
    let _ = serde_json::to_writer(&mut n, v);
    n.0
}

fn largest_string(v: &mut Value) -> Option<&mut String> {
    match v {
        Value::String(s) => Some(s),
        Value::Array(a) => a
            .iter_mut()
            .filter_map(largest_string)
            .max_by_key(|s| s.len()),
        Value::Object(o) => o
            .values_mut()
            .filter_map(largest_string)
            .max_by_key(|s| s.len()),
        _ => None,
    }
}

pub(crate) fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// `s` cut to about `keep` bytes: its first two thirds and its last third (the start of a
/// file and the end of a command's output both matter), with a marker in between that says
/// how much is gone and what to do about it.
#[must_use]
pub fn cut_middle(s: &str, keep: usize) -> String {
    cut_middle_with(s, keep, ASK_FOR_LESS)
}

fn cut_middle_with(s: &str, keep: usize, hint: &str) -> String {
    if s.len() <= keep {
        return s.to_owned();
    }
    let head = floor_boundary(s, keep * 2 / 3);
    let tail = ceil_boundary(s, s.len() - keep / 3);
    let omitted = tail - head;
    format!(
        "{}{MARKER}{omitted} bytes omitted here by crab to protect the context \
         window. {hint}]\n{}",
        &s[..head],
        &s[tail..]
    )
}

/// What a cut result of a tool not named in [`narrower`] says to do.
const ASK_FOR_LESS: &str = "If you need them, ask for a smaller piece: a line range, a \
                            narrower path or pattern, or the head or tail of the output.";

/// How to ask `tool` for less, in the words of its parameters
/// (`sandcrab_protocol::params`).
fn narrower(tool: &str) -> &'static str {
    match tool {
        "file_read" => {
            "To see them, call file_read again with `offset` and `limit` for a smaller line \
             range, or grep for the lines you need."
        }
        "bash" | "process_poll" => {
            "To see them, filter in the command (head, tail, grep), or redirect the output to \
             a file and read a slice of it with file_read."
        }
        "grep" => "To see them, search again with a narrower `pattern`, `root` or `glob`.",
        "glob" => "To see them, ask again with a narrower `pattern` or `root`.",
        "list_dir" => "To see them, list a narrower `path` or a smaller `depth`.",
        _ => ASK_FOR_LESS,
    }
}

/// Room the marker of [`cut_middle`] takes.
const MARKER_ROOM: usize = 320;
/// How [`cut_middle`]'s marker starts: a string that holds it was cut already.
const MARKER: &str = "\n[truncated: ";

fn str_json_len(s: &str) -> usize {
    let mut n = Count(0);
    let _ = serde_json::to_writer(&mut n, s);
    n.0
}

/// Bound a result of `tool` to `max` bytes of JSON: the largest strings in it are cut in
/// the middle ([`cut_middle`], with a marker that says how to ask `tool` for less) until it
/// fits; a result that is large without large strings
/// (thousands of paths) is replaced by a note and its first bytes. Returns the bytes that
/// were omitted, `None` when the result was small enough.
pub fn cap_result(tool: &str, output: &mut Value, max: usize) -> Option<usize> {
    let hint = narrower(tool);
    let size = json_len(output);
    if size <= max {
        return None;
    }
    for _ in 0..16 {
        let now = json_len(output);
        if now <= max {
            break;
        }
        let Some(s) = largest_string(output) else {
            break;
        };
        if s.len() < 1024 || s.contains(MARKER) {
            break;
        }
        // What this string may take as JSON text (escapes included) when everything else
        // stays; never so little that nothing of it is left.
        let budget = max.saturating_sub(now - str_json_len(s)).max(768);
        let mut keep = budget.saturating_sub(MARKER_ROOM).min(s.len() - 1);
        let mut cut = cut_middle_with(s, keep, hint);
        for _ in 0..8 {
            let len = str_json_len(&cut);
            if len <= budget || keep <= 256 {
                break;
            }
            keep = keep.saturating_sub(len - budget + 32).max(256);
            cut = cut_middle_with(s, keep, hint);
        }
        *s = cut;
    }
    if json_len(output) > max {
        let text = output.to_string();
        let mut take = max.saturating_sub(700).max(256);
        loop {
            let head = &text[..floor_boundary(&text, take)];
            let omitted = text.len() - head.len();
            let short = json!({
                "truncated": true,
                "note": format!(
                    "truncated: this tool result was {size} bytes and {omitted} bytes of it \
                     were omitted by crab to protect the context window. What follows \
                     in `head` is the start of its JSON, cut off. {hint}"
                ),
                "head": head,
            });
            if json_len(&short) <= max || take <= 64 {
                *output = short;
                break;
            }
            take /= 2;
        }
    }
    Some(size.saturating_sub(json_len(output)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_the_provider_states_beats_the_family_figure() {
        let c = ContextConfig::default();
        // OpenCode Go's list says 1M for kimi-k3; the family figure is 128k.
        assert_eq!(c.window_stated("kimi-k3", Some(1_048_576)), 1_048_576);
        assert_eq!(c.window_stated("kimi-k3", None), 128_000);
        // A stated 0 (a list entry without a window) says nothing.
        assert_eq!(c.window_stated("kimi-k3", Some(0)), 128_000);
        assert_eq!(c.window_stated("unknown", Some(500_000)), 500_000);
        assert_eq!(c.window_stated("unknown", Some(10)), MIN_WINDOW);
        // The compaction threshold follows: 40% of the usable window.
        let w = c.window_stated("kimi-k3.1-pro", Some(1_048_576));
        assert_eq!(c.compact_at(w), Some((1_048_576 - 20_000) * 40 / 100));
    }

    #[test]
    fn windows_come_from_the_override_the_table_or_the_default() {
        let c = ContextConfig::default();
        assert_eq!(c.window_for("claude-sonnet-5-5"), 200_000);
        assert_eq!(c.window_for("anthropic/claude-haiku-5.5"), 200_000);
        assert_eq!(c.window_for("openai/gpt-5.4-nano"), 272_000);
        assert_eq!(c.window_for("kimi-k3"), 128_000);
        assert_eq!(c.window_for("some/unknown-model"), DEFAULT_WINDOW);
        let c = ContextConfig {
            window: Some(32_000),
            ..ContextConfig::default()
        };
        assert_eq!(c.window_for("claude-sonnet-5-5"), 32_000);
        // The operator's window also beats one the provider states.
        assert_eq!(c.window_stated("kimi-k3.1-pro", Some(1_048_576)), 32_000);
        // 40% of the window less the reserve (which takes at most half of a small
        // window); a quarter of that is kept verbatim.
        assert_eq!(c.compact_at(32_000), Some(6_400));
        assert_eq!(c.keep_tokens(32_000), 1_600);
        let d = ContextConfig::default();
        assert_eq!(d.compact_at(200_000), Some(72_000));
        assert_eq!(d.keep_tokens(200_000), 18_000);
        let off = ContextConfig {
            compact_at_pct: 0,
            ..ContextConfig::default()
        };
        assert_eq!(off.compact_at(200_000), None);
    }

    #[test]
    fn a_result_may_take_a_twelfth_of_the_room_left_in_the_window() {
        // 200k window: 180k usable after the reserve. A round may take a twelfth of what
        // is left, at 2 bytes a token.
        let d = ContextConfig::default();
        assert_eq!(d.result_cap(200_000, 3_000, 1), 29_500);
        assert_eq!(d.result_cap(200_000, 20_000, 1), 26_666);
        assert_eq!(d.result_cap(200_000, 100_000, 1), 13_332);
        // Past the usable window nothing is left: the floor.
        assert_eq!(d.result_cap(200_000, 180_000, 1), MIN_RESULT_BYTES);
        assert_eq!(d.result_cap(200_000, 500_000, 1), MIN_RESULT_BYTES);
        // Strictly tighter as the window fills.
        let caps: Vec<usize> = [0, 20_000, 100_000, 180_000]
            .iter()
            .map(|&u| d.result_cap(200_000, u, 1))
            .collect();
        assert!(caps.windows(2).all(|w| w[0] > w[1]), "{caps:?}");

        // The room does not depend on automatic compaction being on.
        let off = ContextConfig {
            compact_at_pct: 0,
            ..ContextConfig::default()
        };
        for used in [20_000, 100_000, 180_000] {
            assert_eq!(
                off.result_cap(200_000, used, 1),
                d.result_cap(200_000, used, 1)
            );
        }

        // Parallel calls share the round, never below the floor.
        assert_eq!(d.result_cap(200_000, 20_000, 4), 6_666);
        assert_eq!(d.result_cap(200_000, 20_000, 0), 26_666);
        assert_eq!(d.result_cap(200_000, 20_000, 100), MIN_RESULT_BYTES);

        // The configured cap stays the ceiling, also for a huge window.
        assert_eq!(
            d.result_cap(10_000_000, 0, 1),
            DEFAULT_MAX_RESULT_BYTES,
            "the default ceiling"
        );
        let small = ContextConfig {
            max_result_bytes: 8_000,
            ..ContextConfig::default()
        };
        assert_eq!(small.result_cap(200_000, 3_000, 1), 8_000);
        assert_eq!(small.result_cap(200_000, 100_000, 1), 8_000);
        assert_eq!(small.result_cap(200_000, 140_000, 1), 6_666);
    }

    /// Caps sized to the room before the threshold shrink towards the floor as the
    /// conversation nears it, so it creeps up and is never compacted: on the agent bench's
    /// 50-prompt session that sent 16% more tokens than no such caps. Measured to the usable
    /// window, a result at the threshold is still a real share, and the threshold is reached.
    #[test]
    fn a_result_at_the_compaction_threshold_is_not_cut_to_the_floor() {
        let d = ContextConfig::default();
        for window in [128_000, 200_000, 272_000] {
            let at = d.compact_at(window).unwrap();
            let cap = d.result_cap(window, at, 1);
            assert!(cap >= 4 * 1024, "{window}: {cap}");
        }
    }

    #[test]
    fn a_cut_result_says_how_to_ask_the_tool_for_less() {
        let big = || json!({"content": "z".repeat(50_000), "stdout": "", "stderr": ""});
        let marker = |tool: &str| {
            let mut out = big();
            cap_result(tool, &mut out, 8_192).unwrap();
            assert!(json_len(&out) <= 8_192, "{tool}: {}", json_len(&out));
            let text = out["content"].as_str().unwrap();
            let at = text.find(MARKER).unwrap();
            let end = text[at..].find("]\n").unwrap();
            text[at..at + end].to_owned()
        };
        let file_read = marker("file_read");
        assert!(
            file_read.contains("`offset`") && file_read.contains("`limit`"),
            "{file_read}"
        );
        assert!(file_read.contains("grep"), "{file_read}");
        for tool in ["bash", "process_poll"] {
            let m = marker(tool);
            assert!(
                m.contains("head") && m.contains("tail") && m.contains("grep"),
                "{m}"
            );
            assert!(m.contains("file_read"), "{m}");
        }
        let grep = marker("grep");
        assert!(
            grep.contains("`pattern`") && grep.contains("`root`") && grep.contains("`glob`"),
            "{grep}"
        );
        let glob = marker("glob");
        assert!(
            glob.contains("`pattern`") && glob.contains("`root`"),
            "{glob}"
        );
        let list_dir = marker("list_dir");
        assert!(
            list_dir.contains("`path`") && list_dir.contains("`depth`"),
            "{list_dir}"
        );
        let mcp = marker("mcp__docs__search");
        assert!(mcp.contains("smaller piece") && !mcp.contains('`'), "{mcp}");
        // Every marker fits the room set aside for it, with the largest byte count.
        for tool in [
            "file_read",
            "bash",
            "process_poll",
            "grep",
            "glob",
            "list_dir",
            "mcp__x",
        ] {
            // 10 MB omitted: 8 digits of the 20 the largest count has.
            let m = cut_middle_with(&"x".repeat(10_000_000), 0, narrower(tool));
            assert!(m.len() + 12 <= MARKER_ROOM, "{tool}: {}", m.len());
        }

        // A result without a large string names the tool's narrower request in its note.
        let paths: Vec<String> = (0..5_000).map(|i| format!("/work/f{i}.rs")).collect();
        let mut out = json!({"paths": paths});
        cap_result("glob", &mut out, 4_096).unwrap();
        assert!(json_len(&out) <= 4_096);
        let note = out["note"].as_str().unwrap();
        assert!(note.contains("narrower `pattern` or `root`"), "{note}");
    }

    #[test]
    fn the_meter_counts_from_the_last_real_usage_and_estimates_the_growth() {
        let msg = |t: &str| json!({"role": "user", "content": t});
        let mut m = Meter::new(&"s".repeat(300), &[json!({"name": "bash"})]);
        let mut h = vec![msg(&"a".repeat(3_000))];
        // Nothing reported yet: everything is an estimate (system, tools, messages).
        let all = m.used(&h);
        assert!((1_100..1_200).contains(&all), "{all}");
        // The provider counted 5000 prompt tokens (cached ones included) and 200 of answer.
        h.push(msg("answer"));
        let usage = Usage {
            input_tokens: 1_000,
            cache_read_input_tokens: 3_500,
            cache_creation_input_tokens: 500,
            output_tokens: 200,
            cost_nanousd: None,
        };
        m.observe(&usage, h.len());
        assert_eq!(m.used(&h), 5_200);
        // A tool result of 30 kB since then: about 10k tokens on top.
        h.push(msg(&"r".repeat(30_000)));
        let grown = m.used(&h);
        assert!((15_200..15_300).contains(&grown), "{grown}");
        // An image is a fixed amount, not its base64.
        let image = json!({"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "data": "A".repeat(900_000)}}]});
        assert!(estimate_tokens(&image) < 2_000);
        // A rewritten (shorter) history falls back to the estimate; no usage, no anchor.
        h.truncate(1);
        assert_eq!(m.used(&h), all);
        m.observe(&usage, 1);
        m.forget();
        m.observe(&Usage::default(), 1);
        assert_eq!(m.used(&h), all);
        // A window the provider refused is believed over the table, for that model.
        let c = ContextConfig::default();
        assert_eq!(m.window(&c, "kimi-k3", None), 128_000);
        m.learn_overflow(&c, "kimi-k3", None, 60_000);
        assert_eq!(m.window(&c, "kimi-k3", None), 60_000);
        // Also over a window the provider states.
        assert_eq!(m.window(&c, "kimi-k3", Some(1_048_576)), 60_000);
        assert_eq!(m.window(&c, "claude-sonnet-5-5", None), 200_000);
        m.learn_overflow(&c, "claude-sonnet-5-5", None, 250_000);
        assert_eq!(m.window(&c, "claude-sonnet-5-5", None), 200_000);
        // A stated window is believed over the family figure, and learning works below it.
        let mut m = Meter::new("", &[]);
        assert_eq!(m.window(&c, "kimi-k3.1-pro", Some(1_048_576)), 1_048_576);
        m.learn_overflow(&c, "kimi-k3.1-pro", Some(1_048_576), 700_000);
        assert_eq!(m.window(&c, "kimi-k3.1-pro", Some(1_048_576)), 700_000);
    }

    #[test]
    fn a_large_result_is_cut_with_a_marker_and_stays_json() {
        // Small: untouched.
        let mut small = json!({"exit_code": 0, "stdout": "ok"});
        assert_eq!(cap_result("bash", &mut small, 4_096), None);
        assert_eq!(small["stdout"], "ok");

        // One large string: head and tail kept, the marker says how much is gone.
        let body: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let mut out = json!({"path": "/work/big.log", "content": body, "lines": 20_000});
        let omitted = cap_result("file_read", &mut out, 8_192).unwrap();
        assert!(json_len(&out) <= 8_192, "{}", json_len(&out));
        assert!(omitted > 200_000, "{omitted}");
        let text = out["content"].as_str().unwrap();
        assert!(text.starts_with("line 0\n") && text.ends_with("line 19999\n"));
        assert!(
            text.contains("[truncated: ") && text.contains(" bytes omitted"),
            "{text}"
        );
        assert_eq!(out["path"], "/work/big.log");
        assert_eq!(out["lines"], 20_000);

        // Multi-byte text is cut on character boundaries.
        let mut out = json!({"stdout": "é".repeat(40_000), "stderr": "ü".repeat(40_000)});
        cap_result("bash", &mut out, 6_000).unwrap();
        assert!(json_len(&out) <= 6_000);
        assert!(out["stdout"].as_str().unwrap().starts_with('é'));

        // Large without a large string: replaced by a note and the start of the JSON.
        let paths: Vec<String> = (0..5_000)
            .map(|i| format!("/work/src/file{i}.rs"))
            .collect();
        let mut out = json!({"paths": paths});
        cap_result("glob", &mut out, 4_096).unwrap();
        assert!(json_len(&out) <= 4_096, "{}", json_len(&out));
        assert_eq!(out["truncated"], true);
        assert!(
            out["note"]
                .as_str()
                .unwrap()
                .contains("bytes of it were omitted")
        );
        assert!(
            out["head"]
                .as_str()
                .unwrap()
                .starts_with("{\"paths\":[\"/work/src/file0.rs\"")
        );
    }
}
