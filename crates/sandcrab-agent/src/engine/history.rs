//! The conversation ([`History`]) and its helpers: what is echoed back to the API, and the
//! three bounded rewrites of earlier messages (image elision, image rejection, thinking
//! stripped after an edit).

use serde_json::{Value, json};

/// The messages of a conversation, and how much of them the session store already holds.
///
/// Every change goes through a method, so the store can be brought up to date with one
/// record: keep the first [`History::pending`]`.0` messages, replace the rest.
#[derive(Debug, Default)]
pub(crate) struct History {
    messages: Vec<Value>,
    /// `messages[..stored]` are in the store exactly as they are here.
    stored: usize,
    /// Counts the changes of `messages` (never of `stored`): a context provider can tell
    /// whether the history it saw is still current.
    revision: u64,
}

impl History {
    /// A conversation the store already holds (a resumed session).
    pub(crate) fn stored(messages: Vec<Value>) -> Self {
        Self {
            stored: messages.len(),
            messages,
            revision: 0,
        }
    }

    pub(crate) fn as_slice(&self) -> &[Value] {
        &self.messages
    }

    pub(crate) fn len(&self) -> usize {
        self.messages.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// A number that changes with every change of the messages (not of what is stored).
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn push(&mut self, message: Value) {
        self.messages.push(message);
        self.revision += 1;
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if len != self.messages.len() {
            self.revision += 1;
        }
        self.messages.truncate(len);
        self.stored = self.stored.min(len);
    }

    pub(crate) fn clear(&mut self) {
        self.truncate(0);
    }

    /// Rewrite earlier messages. `f` returns the index of the first message it changed.
    pub(crate) fn edit(&mut self, f: impl FnOnce(&mut [Value]) -> Option<usize>) -> Option<usize> {
        let first = f(&mut self.messages);
        if let Some(i) = first {
            self.stored = self.stored.min(i);
            self.revision += 1;
        }
        first
    }

    /// Replace the conversation (a compaction). The leading messages that are the same
    /// stay stored; the rest is written with the next record.
    pub(crate) fn replace(&mut self, messages: Vec<Value>) {
        let same = self
            .messages
            .iter()
            .zip(&messages)
            .take_while(|(a, b)| a == b)
            .count();
        self.stored = self.stored.min(same);
        if self.messages != messages {
            self.revision += 1;
        }
        self.messages = messages;
    }

    /// What the store lacks: how many leading messages it has, and the ones after them.
    pub(crate) fn pending(&self) -> (usize, &[Value]) {
        (self.stored, &self.messages[self.stored..])
    }

    /// The store now holds everything.
    pub(crate) fn mark_stored(&mut self) {
        self.stored = self.messages.len();
    }
}

/// The `(id, name)` of the tool calls of the last message when nothing answers them: the
/// history then cannot be sent (every `tool_use` needs its `tool_result`). That is how a
/// journal ends whose process died while a round of tool calls was running.
#[must_use]
pub fn unanswered_calls(messages: &[Value]) -> Vec<(String, String)> {
    let Some(last) = messages.last().filter(|m| m["role"] == "assistant") else {
        return Vec::new();
    };
    last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| {
            let s = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
            (s("id"), s("name"))
        })
        .collect()
}

/// What to send back for an assistant turn: the content as produced, except that after a
/// mid-output refusal fallback the declined model's `thinking` / `redacted_thinking` /
/// `tool_use` blocks before the last `fallback` block are omitted (the block itself stays).
#[must_use]
pub fn echo_content(content: &[Value]) -> Vec<Value> {
    let Some(fb) = content.iter().rposition(|b| b["type"] == "fallback") else {
        return content.to_vec();
    };
    content
        .iter()
        .enumerate()
        .filter(|(i, b)| {
            *i >= fb
                || !matches!(
                    b["type"].as_str(),
                    Some("thinking" | "redacted_thinking" | "tool_use")
                )
        })
        .map(|(_, b)| b.clone())
        .collect()
}

pub(crate) fn short(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

/// Number of `image` blocks in user messages (top level or inside a `tool_result`).
#[must_use]
pub fn count_images(messages: &[Value]) -> usize {
    fn count(content: &[Value]) -> usize {
        content
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("image") => 1,
                Some("tool_result") => b["content"].as_array().map_or(0, |c| count(c)),
                _ => 0,
            })
            .sum()
    }
    messages
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_array())
        .map(|c| count(c))
        .sum()
}

/// Replace image blocks in `messages[from..]`, oldest first, with a text placeholder
/// `[image <why>: <path> <W>x<H>]`, until at most `keep` images remain in that range.
/// Returns the index of the first message changed.
pub fn replace_images(
    messages: &mut [Value],
    from: usize,
    keep: usize,
    why: &str,
) -> Option<usize> {
    let tail = messages.get_mut(from..)?;
    let mut budget = count_images(tail).saturating_sub(keep);
    let mut first = None;
    for (i, m) in tail.iter_mut().enumerate() {
        if budget == 0 {
            break;
        }
        if m["role"] != "user" {
            continue;
        }
        if let Some(c) = m["content"].as_array_mut()
            && replace_in(c, &mut budget, why) > 0
        {
            first.get_or_insert(from + i);
        }
    }
    first
}

fn replace_in(content: &mut [Value], budget: &mut usize, why: &str) -> usize {
    let mut n = 0;
    for b in content.iter_mut() {
        if b["type"] == "tool_result"
            && let Some(inner) = b["content"].as_array_mut()
        {
            n += replace_in(inner, budget, why);
        }
    }
    let label = image_label(content);
    for b in content.iter_mut() {
        if *budget == 0 {
            break;
        }
        if b["type"] == "image" {
            *b = json!({"type": "text", "text": format!("[image {why}: {label}]")});
            *budget -= 1;
            n += 1;
        }
    }
    n
}

/// `<path> <W>x<H>` from the JSON note next to an image in a `tool_result`.
fn image_label(content: &[Value]) -> String {
    let note = content
        .iter()
        .filter_map(|b| b["text"].as_str())
        .filter_map(|t| serde_json::from_str::<Value>(t).ok())
        .find(|v| v.get("path").is_some());
    let Some(v) = note else {
        return "image".into();
    };
    let path = v["path"].as_str().unwrap_or("image");
    match (v["width"].as_u64(), v["height"].as_u64()) {
        (Some(w), Some(h)) => format!("{path} {w}x{h}"),
        _ => path.to_owned(),
    }
}

/// Drop `thinking` / `redacted_thinking` blocks from the assistant messages at or after
/// `from`: their preceding history was just edited, so models with preserved thinking
/// would reject them. An assistant message left empty gets a placeholder text block.
pub fn strip_thinking_from(messages: &mut [Value], from: usize) {
    for m in messages.iter_mut().skip(from) {
        if m["role"] != "assistant" {
            continue;
        }
        if let Some(c) = m["content"].as_array_mut() {
            c.retain(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
            if c.is_empty() {
                c.push(json!({"type": "text", "text": "…"}));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn echo_drops_declined_blocks_before_fallback() {
        let content = vec![
            json!({"type": "thinking", "thinking": "", "signature": "a"}),
            json!({"type": "text", "text": "partial"}),
            json!({"type": "tool_use", "id": "t0", "name": "bash", "input": {}}),
            json!({"type": "fallback", "from": {"model": "x"}, "to": {"model": "y"}}),
            json!({"type": "thinking", "thinking": "", "signature": "b"}),
            json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {}}),
        ];
        let e = echo_content(&content);
        let types: Vec<&str> = e.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["text", "fallback", "thinking", "tool_use"]);
        assert_eq!(e[3]["id"], "t1");

        let plain = vec![content[0].clone(), content[1].clone()];
        assert_eq!(echo_content(&plain), plain);
    }

    pub(crate) fn image_result(id: &str, path: &str) -> Value {
        let note = json!({"path": path, "width": 1280, "height": 800, "mime": "image/png"});
        json!({"role": "user", "content": [{
            "type": "tool_result",
            "tool_use_id": id,
            "content": [
                {"type": "text", "text": note.to_string()},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
            ],
        }]})
    }

    pub(crate) fn assistant_with_thinking(id: &str) -> Value {
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "tool_use", "id": id, "name": "download", "input": {}},
        ]})
    }

    /// user prompt, then `n` rounds of (assistant with thinking, image tool_result).
    pub(crate) fn history(n: usize) -> Vec<Value> {
        let mut m = vec![json!({"role": "user", "content": "go"})];
        for i in 0..n {
            m.push(assistant_with_thinking(&format!("t{i}")));
            m.push(image_result(&format!("t{i}"), &format!("shot{i}.png")));
        }
        m
    }

    #[test]
    fn elision_keeps_the_most_recent_images() {
        let mut m = history(9);
        assert_eq!(count_images(&m), 9);
        let first = replace_images(&mut m, 0, 4, "elided").unwrap();
        assert_eq!(first, 2, "the oldest image is in message 2");
        assert_eq!(count_images(&m), 4);
        let t = m[2]["content"][0]["content"][1]["text"].as_str().unwrap();
        assert_eq!(t, "[image elided: shot0.png 1280x800]");
        // the newest images are untouched
        assert_eq!(m[18]["content"][0]["content"][1]["type"], "image");
        assert_eq!(m[12]["content"][0]["content"][1]["type"], "image");
        assert_eq!(m[10]["content"][0]["content"][1]["type"], "text");
        // nothing to do when under the cap
        assert!(replace_images(&mut m, 0, 4, "elided").is_none());

        strip_thinking_from(&mut m, first);
        assert_eq!(
            m[1]["content"][0]["type"], "thinking",
            "before the edit: kept"
        );
        for a in m.iter().skip(first).filter(|x| x["role"] == "assistant") {
            assert_eq!(a["content"].as_array().unwrap().len(), 1);
            assert_eq!(a["content"][0]["type"], "tool_use");
        }
        let mut only = vec![
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": "s"}]}),
        ];
        strip_thinking_from(&mut only, 0);
        assert_eq!(only[0]["content"][0]["type"], "text");
    }

    #[test]
    fn pending_is_the_smallest_change_that_brings_the_store_up_to_date() {
        let mut h = History::stored(history(2));
        assert_eq!(h.pending(), (5, &[][..]));
        h.push(json!({"role": "user", "content": "more"}));
        assert_eq!(h.pending().0, 5);
        assert_eq!(h.pending().1.len(), 1);
        // An edit of message 2 makes everything from there on pending.
        let first = h.edit(|m| {
            let first = replace_images(m, 0, 1, "elided")?;
            strip_thinking_from(m, first);
            Some(first)
        });
        assert_eq!(first, Some(2));
        assert_eq!(h.pending().0, 2);
        assert_eq!(h.pending().1.len(), 4);
        h.mark_stored();
        assert_eq!(h.pending(), (6, &[][..]));
        // An edit that changed nothing leaves the mark alone; a rollback moves it back.
        assert_eq!(h.edit(|m| replace_images(m, 0, 1, "elided")), None);
        assert_eq!(h.pending().0, 6);
        h.truncate(4);
        assert_eq!(h.pending(), (4, &[][..]));
        h.clear();
        assert!(h.is_empty());
        assert_eq!(h.pending().0, 0);
    }
}
