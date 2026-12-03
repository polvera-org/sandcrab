//! Compaction: replacing the older part of a conversation by a summary, so that a long
//! session never reaches the end of the model's context window.
//!
//! This module is the part without a model call: where to cut ([`cut_index`]), what to ask
//! the model for ([`COMPACT_PROMPT`], [`summary_request`]), and how the new history is put
//! together ([`rebuild`]). The turn loop makes the call and swaps the history.
//!
//! The shape of a compacted history:
//!
//! ```text
//!   user       [project instructions, unchanged] [<conversation_summary> ... ]
//!   assistant  ┐ the most recent messages, as they were (thinking blocks removed: their
//!   user       ┘ preceding history changed)
//! ```
//!
//! - The cut never separates a `tool_use` from its `tool_result`: the kept part starts at a
//!   user prompt or at an assistant message, never at a message of tool results.
//! - The system prompt and the tool definitions are not touched, and the project
//!   instruction block stays the first block of the first message, byte for byte: the
//!   prefix a provider caches up to there survives every compaction.
//! - What the user wrote is carried word for word in the summary message by the harness
//!   itself ([`user_messages`]), not left to the model's summary, and is carried again
//!   through later compactions.

use serde_json::{Value, json};

use super::context::{cut_middle, estimate_tokens};
use super::history::strip_thinking_from;

/// How a summary block starts. Also how an earlier one is recognised.
pub const SUMMARY_OPEN: &str = "<conversation_summary>";
/// How the project instruction block of the first message starts
/// ([`crate::instructions`]).
pub const INSTRUCTIONS_OPEN: &str = "<project_instructions>";
/// What the harness says after a response that `max_tokens` cut off. Not a user message.
pub(crate) const MAX_TOKENS_CONTINUE: &str = "(Your previous response was cut off by the max_tokens limit. Continue from where you stopped.)";

/// How the note starts that a compaction in the middle of a turn ends the conversation
/// with ([`CONTINUE_NOTE`]).
pub const NOTE_OPEN: &str = "<harness_note>";

/// What the conversation ends with after a compaction in the middle of a turn. Without
/// it, a model that sees a summary followed by one last tool result tends to report on
/// that result and stop, although most of the request is still open. It is written by the
/// harness, is the last thing in the request, and is never added when a compaction happens
/// between turns (there is nothing to continue then: the user speaks next).
pub const CONTINUE_NOTE: &str = "<harness_note>\n\
This note is from the agent harness, not from the user. At this point the conversation was \
compacted in the middle of your work, and the user's request was NOT finished. Do not answer \
this note, do not summarise, and do not report progress. Continue the work now: take the \
\"Next step\" of the summary above with your next tool call, then go on through \"Remaining\" \
until everything the user asked for is done. Only then give the final answer, and make it the \
answer to the user's whole request, not to the last step.\n\
</harness_note>";

/// The most bytes of one user message carried verbatim through a compaction, and of all of
/// them together. A longer message keeps its start and its end.
const USER_MESSAGE_BYTES: usize = 6 * 1024;
const USER_MESSAGES_BYTES: usize = 24 * 1024;
/// The most bytes of one tool result in the summary request's second, smaller attempt.
const CLIPPED_RESULT_BYTES: usize = 1_500;

/// What the model is asked when a conversation is compacted. Sent as the last user message
/// after the messages to summarise, with the session's own system prompt and tools, so the
/// request shares its (cached) prefix with the requests before it.
pub const COMPACT_PROMPT: &str = "\
This message is from the agent harness, not from the user. Stop working on the task for one \
reply.

The conversation is about to exceed the model's context window. Everything above this \
message will be replaced by a summary that you write now. The work then continues with only \
that summary, the few most recent messages and the files in the sandbox: whatever you leave \
out is lost.

Do not call any tool. Reply with the summary only, as plain text, in these sections:

1. Task: what the user asked for, overall and most recently, and what counts as done. Quote \
the user's own words for requirements, constraints and preferences instead of paraphrasing \
them.
2. Decisions: the choices made and why, the approaches that were tried and dropped and the \
reason, and everything the user corrected.
3. Files: every file created, edited, deleted or moved, with its path and what changed in \
it; and files that were only read, when what they contain matters for the rest of the work \
(name the functions, types and lines).
4. Commands: the commands that were run and matter (builds, tests, installs, servers, git), \
each with its outcome: passed, failed and with which error, or still running (process ids, \
ports).
5. State: what works now, what is broken, and the errors that are not resolved, with their \
exact text.
6. Progress, as three lists, with exactly these headings:
   Done so far: every part of the user's request that is finished, each with its result. \
Include, word for word, every value, name or piece of content that was obtained and that a \
later step or the final answer needs: it will not be available again.
   Remaining: every part that is not done yet, each one named (never just: the rest).
   Next step: the one action to take next, as the exact tool call to make, in enough detail \
to take it without reading anything again. If the whole request is finished, write: none.
7. Instructions in force: the rules of the project instruction files and the standing \
instructions of the user that still apply.

Be specific: exact paths, names, commands, numbers and error text. Leave out pleasantries \
and reasoning that led nowhere. If the conversation starts with an earlier summary, carry \
over everything from it that still matters.";

/// Is this a user message that answers tool calls?
fn is_tool_results(m: &Value) -> bool {
    m["role"] == "user"
        && m["content"]
            .as_array()
            .is_some_and(|c| c.iter().any(|b| b["type"] == "tool_result"))
}

/// Where to cut `messages` for a compaction: `messages[..k]` are summarised,
/// `messages[k..]` are kept as they are. `None` when there is nothing worth summarising.
///
/// `k` is the earliest point from which the kept messages fit `keep_tokens`, moved later
/// until the kept part does not start with tool results (their `tool_use` would be gone).
/// At the very end that rule always holds, so a single huge recent round is summarised
/// with the rest instead of being kept.
#[must_use]
pub fn cut_index(messages: &[Value], keep_tokens: u64) -> Option<usize> {
    let len = messages.len();
    let mut k = len;
    let mut kept = 0u64;
    while k > 0 {
        kept += estimate_tokens(&messages[k - 1]);
        if kept > keep_tokens {
            break;
        }
        k -= 1;
    }
    while k < len && is_tool_results(&messages[k]) {
        k += 1;
    }
    // One message is no conversation to summarise (and the first one holds the prompt).
    (k >= 2).then_some(k)
}

/// The text blocks of a user message that are the user's own: not tool results, not the
/// project instructions, not an earlier summary.
fn own_text(m: &Value) -> Option<String> {
    match &m["content"] {
        Value::String(s) if s != MAX_TOKENS_CONTINUE => Some(s.clone()),
        Value::Array(blocks) if !is_tool_results(m) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .filter(|t| {
                    !t.starts_with(SUMMARY_OPEN)
                        && !t.starts_with(INSTRUCTIONS_OPEN)
                        && !t.starts_with(NOTE_OPEN)
                        && *t != MAX_TOKENS_CONTINUE
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        _ => None,
    }
}

/// The summary block of a message, if it has one.
fn summary_block(m: &Value) -> Option<&str> {
    m["content"]
        .as_array()?
        .iter()
        .filter_map(|b| b["text"].as_str())
        .find(|t| t.starts_with(SUMMARY_OPEN))
}

const USER_OPEN: &str = "<user_message>\n";
const USER_CLOSE: &str = "\n</user_message>";

/// What the user wrote in `messages`, oldest first, word for word: the prompts, and the
/// ones an earlier summary in `messages` already carried.
///
/// Bounded: a message longer than 6 KiB keeps its start and its end around a marker, and
/// past 24 KiB in all the first message (the original task) and the most recent ones are
/// kept and a line says how many were left out.
#[must_use]
pub fn user_messages(messages: &[Value]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for m in messages.iter().filter(|m| m["role"] == "user") {
        if let Some(old) = summary_block(m) {
            let mut rest = old;
            while let Some(start) = rest.find(USER_OPEN) {
                let body = &rest[start + USER_OPEN.len()..];
                let Some(end) = body.find(USER_CLOSE) else {
                    break;
                };
                all.push(body[..end].to_owned());
                rest = &body[end + USER_CLOSE.len()..];
            }
        }
        if let Some(text) = own_text(m).filter(|t| !t.trim().is_empty()) {
            all.push(cut_middle(&text, USER_MESSAGE_BYTES));
        }
    }
    let total: usize = all.iter().map(String::len).sum();
    if total <= USER_MESSAGES_BYTES || all.len() <= 2 {
        return all;
    }
    // The first (the task as it was given) and as many of the latest as fit.
    let mut room = USER_MESSAGES_BYTES.saturating_sub(all[0].len());
    let mut from = all.len();
    while from > 1 && all[from - 1].len() <= room {
        room -= all[from - 1].len();
        from -= 1;
    }
    let from = from.min(all.len() - 1);
    let dropped = from - 1;
    let mut out = vec![all[0].clone()];
    if dropped > 0 {
        out.push(format!(
            "[{dropped} earlier message(s) of the user are not repeated here]"
        ));
    }
    out.extend(all[from..].iter().cloned());
    out
}

/// The messages of the request that asks for the summary of `prefix`.
///
/// `clipped`: the smaller second attempt, for a prefix that does not fit the window itself:
/// tool results are cut short, images and thinking blocks are dropped.
#[must_use]
pub fn summary_request(prefix: &[Value], clipped: bool) -> Vec<Value> {
    let mut out: Vec<Value> = if clipped {
        prefix.iter().map(clip).collect()
    } else {
        prefix.to_vec()
    };
    out.push(json!({"role": "user", "content": COMPACT_PROMPT}));
    out
}

fn clip(m: &Value) -> Value {
    let Some(blocks) = m["content"].as_array() else {
        return m.clone();
    };
    let mut blocks: Vec<Value> = blocks
        .iter()
        .filter(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .map(|b| match b["type"].as_str() {
            Some("image") => json!({"type": "text", "text": "[image]"}),
            Some("tool_result") => {
                let text = match &b["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .map(|p| p["text"].as_str().unwrap_or("[image]"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                let mut b = b.clone();
                b["content"] = json!(cut_middle(&text, CLIPPED_RESULT_BYTES));
                b
            }
            _ => b.clone(),
        })
        .collect();
    if blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": "…"}));
    }
    json!({"role": m["role"], "content": blocks})
}

/// The summary a response holds: its text blocks. `None` when it has no text (the model
/// called a tool instead, or declined).
#[must_use]
pub fn summary_text(content: &[Value]) -> Option<String> {
    let text: Vec<&str> = content
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .filter(|t| !t.trim().is_empty())
        .collect();
    (!text.is_empty()).then(|| text.join("\n\n").trim().to_owned())
}

/// The block that stands in for the summarised messages.
#[must_use]
pub fn summary_message(users: &[String], summary: &str) -> String {
    let mut s = format!(
        "{SUMMARY_OPEN}\n\
         The conversation up to here was compacted to fit the model's context window: the \
         messages before this one are gone and this block stands in for them. The files in \
         the sandbox are as the work left them. Read a file again before you rely on what \
         it contained.\n\n"
    );
    if !users.is_empty() {
        s.push_str("<user_messages>\nWhat the user wrote, word for word, oldest first:\n");
        for u in users {
            s.push_str(USER_OPEN);
            s.push_str(u);
            s.push_str(USER_CLOSE);
            s.push('\n');
        }
        s.push_str("</user_messages>\n\n");
    }
    s.push_str("<summary>\n");
    s.push_str(summary);
    s.push_str("\n</summary>\n</conversation_summary>");
    s
}

/// The history after a compaction at `k`: one user message with the project instructions
/// (as they were) and the summary, then `messages[k..]`.
///
/// When the kept part starts with a user prompt, the summary goes in front of that prompt
/// in the same message, so user and assistant messages keep alternating. Thinking blocks of
/// the kept assistant messages are removed: what preceded them is no longer what they were
/// signed over (as after every other edit of earlier messages).
///
/// `mid_turn`: the compaction happens inside a turn, between two model requests. The
/// conversation then ends with [`CONTINUE_NOTE`], as the last block of its last user
/// message (after the tool results of the last round, or after the summary when nothing
/// was kept), so that the next thing the model does is go on with the work.
#[must_use]
pub fn rebuild(messages: &[Value], k: usize, summary: &str, mid_turn: bool) -> Vec<Value> {
    let users = user_messages(&messages[..k]);
    let mut head: Vec<Value> = messages
        .first()
        .and_then(|m| m["content"].as_array())
        .into_iter()
        .flatten()
        .take_while(|b| {
            b["type"] == "text"
                && b["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with(INSTRUCTIONS_OPEN))
        })
        .cloned()
        .collect();
    head.push(json!({"type": "text", "text": summary_message(&users, summary)}));

    let mut kept = messages[k..].to_vec();
    strip_thinking_from(&mut kept, 0);
    let mut out = Vec::with_capacity(kept.len() + 1);
    let mut rest = kept.into_iter().peekable();
    if rest.peek().is_some_and(|m| m["role"] == "user") {
        let first = rest.next().expect("peeked");
        match &first["content"] {
            Value::String(s) => head.push(json!({"type": "text", "text": s})),
            Value::Array(blocks) => head.extend(blocks.iter().cloned()),
            _ => {}
        }
    }
    out.push(json!({"role": "user", "content": head}));
    out.extend(rest);
    if mid_turn {
        let note = json!({"type": "text", "text": CONTINUE_NOTE});
        match out.last_mut() {
            Some(last) if last["role"] == "user" => {
                let mut blocks = match last["content"].take() {
                    Value::String(s) => vec![json!({"type": "text", "text": s})],
                    Value::Array(blocks) => blocks,
                    _ => Vec::new(),
                };
                blocks.push(note);
                last["content"] = Value::Array(blocks);
            }
            _ => out.push(json!({"role": "user", "content": [note]})),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(t: &str) -> Value {
        json!({"role": "user", "content": t})
    }

    fn call(id: &str) -> Value {
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "hm", "signature": "sig"},
            {"type": "tool_use", "id": id, "name": "bash", "input": {"command": "ls"}},
        ]})
    }

    fn result(id: &str, bytes: usize) -> Value {
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": "x".repeat(bytes)},
        ]})
    }

    fn said(t: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": t}]})
    }

    /// prompt, then `n` rounds of (call, 3 kB result ≈ 1k tokens), then an answer.
    fn turn(prompt: &str, n: usize) -> Vec<Value> {
        let mut m = vec![user(prompt)];
        for i in 0..n {
            m.push(call(&format!("{prompt}-{i}")));
            m.push(result(&format!("{prompt}-{i}"), 3_000));
        }
        m.push(said("done"));
        m
    }

    /// Every `tool_result` follows the message with its `tool_use`, and roles alternate.
    fn assert_sendable(messages: &[Value]) {
        assert_eq!(messages[0]["role"], "user");
        for (i, m) in messages.iter().enumerate() {
            if i > 0 {
                assert_ne!(m["role"], messages[i - 1]["role"], "message {i}");
            }
            for b in m["content"].as_array().into_iter().flatten() {
                if b["type"] == "tool_result" {
                    let id = &b["tool_use_id"];
                    let before = messages[i - 1]["content"].as_array().unwrap();
                    assert!(
                        before
                            .iter()
                            .any(|u| u["type"] == "tool_use" && &u["id"] == id),
                        "result {id} at {i} has no call before it"
                    );
                }
            }
        }
    }

    #[test]
    fn the_cut_keeps_recent_messages_and_never_starts_with_tool_results() {
        let mut m = turn("first", 6);
        m.extend(turn("second", 6));
        assert_eq!(m.len(), 28);
        // Everything fits: nothing older than the kept part.
        assert_eq!(cut_index(&m, 1_000_000), None);
        // Room for about three rounds: the kept part starts at an assistant message.
        let k = cut_index(&m, 3_200).unwrap();
        assert!((20..27).contains(&k), "{k}");
        assert_eq!(m[k]["role"], "assistant");
        // Whatever the budget, the kept part never starts with tool results.
        for keep in (0..16_000).step_by(250) {
            if let Some(k) = cut_index(&m, keep) {
                assert!(k >= 2 && k <= m.len());
                assert!(
                    k == m.len() || !is_tool_results(&m[k]),
                    "keep {keep}: k {k}"
                );
                assert_sendable(&rebuild(&m, k, "S", false));
            }
        }
        // No room at all: everything is summarised.
        assert_eq!(cut_index(&m, 0), Some(m.len()));
        // In the middle of a round (the history ends with tool results), with a last
        // result larger than the budget: it is summarised too, not kept.
        let mut mid = turn("first", 3);
        mid.pop();
        mid.push(call("big"));
        mid.push(result("big", 90_000));
        assert_eq!(cut_index(&mid, 3_200), Some(mid.len()));
        // A conversation of one message has nothing to summarise.
        assert_eq!(cut_index(&[user("hi")], 0), None);
    }

    #[test]
    fn the_new_history_keeps_instructions_user_words_and_the_recent_part() {
        let instructions = json!({"type": "text", "text": "<project_instructions>\nuse pnpm\n</project_instructions>"});
        let mut m = vec![json!({"role": "user", "content": [
            instructions.clone(),
            {"type": "text", "text": "Port the parser to Rust. Never touch vendor/."},
        ]})];
        m.extend(turn("x", 3).into_iter().skip(1));
        m.extend(turn("Also keep the CLI flags as they are.", 2));
        // Keep the last round and the answer.
        let k = m.len() - 3;
        assert_eq!(m[k]["role"], "assistant");
        let new = rebuild(&m, k, "1. Task: port the parser.", false);
        assert_sendable(&new);
        assert_eq!(new.len(), 4);
        // The instruction block is the first block, byte for byte; the summary follows.
        assert_eq!(new[0]["content"][0], instructions);
        let block = new[0]["content"][1]["text"].as_str().unwrap();
        assert!(block.starts_with(SUMMARY_OPEN) && block.ends_with("</conversation_summary>"));
        assert!(block.contains("<summary>\n1. Task: port the parser.\n</summary>"));
        // What the user wrote is there word for word, in order; tool results are not.
        let first = block
            .find("<user_message>\nPort the parser to Rust. Never touch vendor/.\n</user_message>");
        let second =
            block.find("<user_message>\nAlso keep the CLI flags as they are.\n</user_message>");
        assert!(first.is_some() && first < second, "{block}");
        assert!(!block.contains("xxxx") && !block.contains("use pnpm"));
        // The kept messages are as they were, without their thinking blocks.
        assert_eq!(new[1]["content"], json!([m[k]["content"][1]]));
        assert_eq!(new[2..], m[k + 1..]);

        // A second compaction carries the user's words again, once each.
        let mut later = new.clone();
        later.extend(turn("And add a --json flag.", 2));
        let again = rebuild(&later, later.len() - 1, "2. Task: still the parser.", false);
        assert_sendable(&again);
        assert_eq!(again[0]["content"][0], instructions);
        let block = again[0]["content"][1]["text"].as_str().unwrap();
        for said in [
            "Port the parser to Rust. Never touch vendor/.",
            "Also keep the CLI flags as they are.",
            "And add a --json flag.",
        ] {
            assert_eq!(block.matches(said).count(), 1, "{said}: {block}");
        }
        assert!(!block.contains("1. Task: port the parser."));
        assert_eq!(block.matches(SUMMARY_OPEN).count(), 1);

        // Kept part starting at a user prompt: one user message, summary before the prompt.
        let mut two = turn("one", 1);
        two.extend(turn("two", 1));
        let new = rebuild(&two, 4, "S", false);
        assert_sendable(&new);
        let blocks = new[0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1], json!({"type": "text", "text": "two"}));
        // Nothing kept: the summary alone.
        assert_eq!(rebuild(&two, two.len(), "S", false).len(), 1);
    }

    #[test]
    fn user_words_are_bounded_and_harness_text_is_not_a_user_message() {
        let mut m = vec![user("the task"), said("ok"), user(MAX_TOKENS_CONTINUE)];
        m.push(result("t", 10));
        assert_eq!(user_messages(&m), ["the task"]);
        // A very long message keeps its start and end.
        let long = format!("START {} END", "y".repeat(20_000));
        let got = user_messages(&[user(&long)]);
        assert!(got[0].len() < 7_000 && got[0].starts_with("START") && got[0].ends_with("END"));
        // Many messages: the first and the latest stay, a line says what is missing.
        let many: Vec<Value> = (0..12)
            .map(|i| user(&format!("{i} {}", "z".repeat(5_000))))
            .collect();
        let got = user_messages(&many);
        assert!(got.iter().map(String::len).sum::<usize>() <= USER_MESSAGES_BYTES + 100);
        assert!(got[0].starts_with("0 ") && got.last().unwrap().starts_with("11 "));
        assert!(
            got[1].contains("earlier message(s) of the user are not repeated"),
            "{}",
            got[1]
        );
    }

    #[test]
    fn the_summary_request_ends_with_the_prompt_and_can_be_clipped() {
        let mut m = turn("go", 2);
        m[2]["content"][0]["content"] = json!([
            {"type": "text", "text": "q".repeat(50_000)},
            {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
        ]);
        let full = summary_request(&m, false);
        assert_eq!(full[..m.len()], m[..]);
        assert_eq!(full.last().unwrap()["content"], COMPACT_PROMPT);
        let small = summary_request(&m, true);
        assert_eq!(small.len(), m.len() + 1);
        let clipped = small[2]["content"][0]["content"].as_str().unwrap();
        assert!(
            clipped.len() < 2_000 && clipped.contains("[truncated: "),
            "{clipped}"
        );
        assert_eq!(small[2]["content"][0]["tool_use_id"], "go-0");
        // Thinking is dropped, the call stays.
        assert_eq!(small[1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(small[1]["content"][0]["type"], "tool_use");
        assert_eq!(summary_text(&[json!({"type": "tool_use"})]), None);
        assert_eq!(
            summary_text(&[
                said("a")["content"][0].clone(),
                said(" b ")["content"][0].clone()
            ])
            .as_deref(),
            Some("a\n\n b")
        );
    }

    /// A compaction inside a turn ends the conversation with the harness's note to go on;
    /// one between turns does not, and the note is never taken for something the user said.
    #[test]
    fn a_mid_turn_compaction_ends_with_the_note_to_continue() {
        let note = json!({"type": "text", "text": CONTINUE_NOTE});
        // In the middle of a turn: the history ends with tool results.
        let mut m = turn("read all twelve files", 5);
        m.pop();
        // The last round is kept: the note follows its tool result, in the same message.
        let k = m.len() - 2;
        let new = rebuild(&m, k, "S", true);
        assert_sendable(&new);
        assert_eq!(new.len(), 3);
        let last = new[2]["content"].as_array().unwrap();
        assert_eq!(last.len(), 2);
        assert_eq!(last[0]["type"], "tool_result");
        assert_eq!(last[1], note);
        // Nothing kept: the note is the last block of the summary message.
        let new = rebuild(&m, m.len(), "S", true);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0]["content"].as_array().unwrap().last().unwrap(), &note);
        // After a cut-off answer: the harness's "continue" stays, the note follows it.
        let mut cut = m.clone();
        cut.push(said("partial"));
        cut.push(user(MAX_TOKENS_CONTINUE));
        let new = rebuild(&cut, cut.len() - 2, "S", true);
        assert_sendable(&new);
        assert_eq!(
            new.last().unwrap()["content"],
            json!([{"type": "text", "text": MAX_TOKENS_CONTINUE}, note])
        );
        // Between turns: no note anywhere.
        for (k, mid) in [(k, false), (m.len(), false)] {
            let new = rebuild(&m, k, "S", mid);
            assert!(
                !serde_json::to_string(&new)
                    .unwrap()
                    .contains("harness_note")
            );
        }
        // A later compaction does not carry the note (or the harness's "continue") as
        // words of the user.
        let mut later = rebuild(&cut, cut.len() - 2, "S", true);
        later.push(said("done"));
        later.extend(turn("thanks, now the tests", 1));
        let users = user_messages(&later);
        assert_eq!(users, ["read all twelve files", "thanks, now the tests"]);
        // The note says what it must: not finished, continue, no progress report.
        for needle in [
            "NOT finished",
            "Next step",
            "do not report progress",
            "not from the user",
        ] {
            assert!(CONTINUE_NOTE.contains(needle), "{needle}");
        }
        for needle in ["Done so far:", "Remaining:", "Next step:"] {
            assert!(COMPACT_PROMPT.contains(needle), "{needle}");
        }
    }
}
