//! Terminal output: one consumer of the engine's event stream. Streamed text, dim progress
//! notes, compact tool-call lines, and the timing lines of `--timings`.

use std::io::{IsTerminal, Write};

use crate::engine::timing::human_us;
use crate::engine::{EventKind, Notice, TurnOutcome, TurnTimings};
use crate::tools::{ToolOutcome, preview_output, summarize_call, summarize_result};

/// Lines of tool output shown under a call line.
pub const PREVIEW_LINES: usize = 8;

#[derive(Debug, Clone)]
pub struct Ui {
    color: bool,
    quiet: bool,
    at_line_start: bool,
    /// Print timing marks (`--timings`).
    pub timings: bool,
    /// While set, output is collected here instead of being written (see [`Self::capture`]).
    captured: Option<String>,
}

impl Default for Ui {
    fn default() -> Self {
        Self::new(std::io::stdout().is_terminal(), false)
    }
}

impl Ui {
    #[must_use]
    pub fn new(color: bool, quiet: bool) -> Self {
        Self {
            color,
            quiet,
            at_line_start: true,
            timings: false,
            captured: None,
        }
    }

    /// Silent UI (tests).
    #[must_use]
    pub fn quiet() -> Self {
        Self::new(false, true)
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    }

    #[must_use]
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    #[must_use]
    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    fn write(&mut self, s: &str) {
        if self.quiet || s.is_empty() {
            return;
        }
        if let Some(buf) = &mut self.captured {
            buf.push_str(s);
        } else {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(s.as_bytes());
            let _ = out.flush();
        }
        self.at_line_start = s.ends_with('\n');
    }

    /// Collect output instead of printing it, until [`Self::end_capture`]: for output that
    /// must go through the line editor while it owns the terminal.
    pub fn begin_capture(&mut self) {
        self.captured = Some(String::new());
        self.at_line_start = true;
    }

    /// What was collected since [`Self::begin_capture`] (complete lines).
    pub fn end_capture(&mut self) -> String {
        self.newline();
        self.captured.take().unwrap_or_default()
    }

    /// Print text as it is.
    pub fn raw(&mut self, s: &str) {
        self.write(s);
    }

    /// Make sure the next output starts on a fresh line.
    pub fn newline(&mut self) {
        if !self.at_line_start {
            self.write("\n");
        }
    }

    pub fn line(&mut self, s: &str) {
        self.newline();
        self.write(&format!("{s}\n"));
    }

    pub fn info(&mut self, s: &str) {
        let d = self.dim(s);
        self.line(&d);
    }

    /// A timing line, only with `--timings`.
    pub fn timing(&mut self, s: &str) {
        if self.timings {
            self.info(&format!("⏱ {s}"));
        }
    }

    /// `▸ bash  npm run build  (1.2s, exit 0)` + a few lines of output.
    pub fn tool(&mut self, o: &ToolOutcome) {
        let args = summarize_call(&o.name, &o.input);
        let status = summarize_result(&o.name, &o.output, o.is_error);
        let secs = o.elapsed.as_secs_f64();
        let meta = format!("({secs:.1}s, {status})");
        let meta = if o.is_error {
            self.paint("31", &meta)
        } else {
            self.dim(&meta)
        };
        let head = format!(
            "{} {}  {}  {}",
            self.paint("36", "▸"),
            self.bold(&o.name),
            args,
            meta
        );
        self.line(&head);
        if let Some(p) = preview_output(&o.name, &o.output, o.is_error, PREVIEW_LINES) {
            let indented: String = p.lines().map(|l| format!("  {l}\n")).collect();
            let d = self.dim(indented.trim_end_matches('\n'));
            self.line(&d);
        }
    }

    /// `… bash  npm run build  still running (35s)`: a tool call that has run for a while,
    /// so a long command is not mistaken for a hung session.
    pub fn running(&mut self, name: &str, input: &serde_json::Value, secs: u64) {
        let args = summarize_call(name, input);
        self.info(&format!("… {name}  {args}  still running ({secs}s)"));
    }

    /// Render one engine event of a turn. Session-level events (`Ready`, `SandboxReady`,
    /// `SandboxFailed`, `SandboxStopped`, `Closed`) are the session's to render: it knows
    /// the banner.
    pub fn render(&mut self, ev: &EventKind) {
        match ev {
            EventKind::BlockStarted { kind } => {
                if kind == "text" {
                    self.newline();
                }
            }
            EventKind::BlockFinished { .. } => self.newline(),
            EventKind::TextDelta { text } => self.write(text),
            EventKind::ThinkingDelta { text } => {
                if self.at_line_start && !text.is_empty() {
                    let mark = self.dim("· ");
                    self.write(&mark);
                }
                let s = self.paint("2;3", text);
                self.write(&s);
            }
            EventKind::Retry {
                attempt,
                wait,
                reason,
            } => {
                let msg = format!("[retry {attempt} in {:.1}s: {reason}]", wait.as_secs_f64());
                let d = self.paint("33", &msg);
                self.line(&d);
            }
            EventKind::ToolCallFinished { outcome, timing } => {
                // A call answered without being dispatched (refusal, cut-off response,
                // interrupt) gets no line: the notice or the turn's end says what happened.
                // The exceptions are the ones the user would otherwise not hear about.
                let shown = timing.is_some()
                    || outcome.output["error"]["code"]
                        .as_str()
                        .is_some_and(|c| matches!(c, "INVALID_JSON" | "sandbox_unavailable"));
                if shown {
                    self.tool(outcome);
                }
            }
            EventKind::Notice(n) => self.notice(n),
            EventKind::Error { message } => self.line(&format!("error: {message}")),
            EventKind::TurnFinished {
                outcome, timings, ..
            } => {
                match outcome {
                    TurnOutcome::Done => self.newline(),
                    TurnOutcome::Interrupted => self.info("⏹ interrupted"),
                    TurnOutcome::SandboxLost(msg) => {
                        self.line(&format!("error: sandbox unusable: {msg}"));
                    }
                    // Said already, by the error or the notice that came with it.
                    TurnOutcome::MaxTurns
                    | TurnOutcome::Refused
                    | TurnOutcome::Failed(_)
                    | TurnOutcome::ContextFull(_)
                    | TurnOutcome::BudgetExceeded(_)
                    | TurnOutcome::LoopDetected(_) => {}
                }
                self.turn_timings(timings);
            }
            EventKind::HistoryReset => self.info("conversation cleared"),
            EventKind::Compacted {
                reason,
                method,
                messages_before,
                messages_after,
                tokens_before,
                tokens_after,
                window,
            } => self.info(&format!(
                "[context compacted ({}, {}): {} → {} of {} tokens, {messages_before} → \
                 {messages_after} messages]",
                reason.as_str(),
                method.as_str(),
                crate::cost::human(*tokens_before),
                crate::cost::human(*tokens_after),
                crate::cost::human(*window),
            )),
            EventKind::Ready { .. }
            | EventKind::SandboxReady { .. }
            | EventKind::SandboxFailed { .. }
            | EventKind::SandboxStopped { .. }
            | EventKind::TurnStarted { .. }
            | EventKind::Usage { .. }
            | EventKind::ToolCallStarted { .. }
            // A caller tool call gets its line when its answer comes.
            | EventKind::ToolCallWaiting { .. }
            | EventKind::Closed { .. } => {}
        }
    }

    fn notice(&mut self, n: &Notice) {
        match n {
            Notice::MaxTokensContinue => self.info("[max_tokens: asking the model to continue]"),
            Notice::MaxTokensToolTruncated => {
                self.info("[max_tokens: tool call truncated, not run]");
            }
            Notice::ImageRejected => {
                self.info("⚠ the API rejected an image; retrying without it");
            }
            Notice::RolledBack => self.info(
                "this turn was rolled back; the conversation continues from before it \
                 (sandbox changes made during the turn remain)",
            ),
            Notice::ImagesElided => {}
            Notice::Refused { category } => self.line(&format!(
                "⚠ the model declined this request (category: {category})"
            )),
            Notice::MaxTurns { max } => {
                self.line(&format!("⚠ stopped after {max} model turns (--max-turns)"));
            }
        }
    }

    /// The marks of a turn (`--timings`): one summary line and one line per step.
    pub fn turn_timings(&mut self, t: &TurnTimings) {
        if !self.timings {
            return;
        }
        for l in timing_lines(t) {
            self.timing(&l);
        }
    }
}

/// The `--timings` lines of one turn.
#[must_use]
pub fn timing_lines(t: &TurnTimings) -> Vec<String> {
    let opt = |v: Option<u64>| v.map_or_else(|| "n/a".to_owned(), human_us);
    let mut out = vec![format!(
        "turn {}  first token {} (harness {}, model {})  harness overhead {} over {} step(s)",
        human_us(t.total_us),
        opt(t.first_token_us()),
        opt(t.harness_first_token_us()),
        opt(t.model_first_token_us()),
        human_us(t.overhead_us()),
        t.steps.len(),
    )];
    if t.compaction_us() > 0 {
        out[0].push_str(&format!("  compaction {}", human_us(t.compaction_us())));
    }
    for s in &t.steps {
        let mut l = format!(
            "  step {}: {}  model {}  overhead {}",
            s.step,
            human_us(s.wall_us()),
            human_us(s.model_us()),
            human_us(s.overhead_us()),
        );
        if s.compaction_us > 0 {
            l.push_str(&format!("  compaction {}", human_us(s.compaction_us)));
        }
        if s.retries > 0 {
            l.push_str(&format!("  retries {}", s.retries));
        }
        if s.sandbox_wait_us >= 1_000 {
            l.push_str(&format!(
                "  waited for sandbox {}",
                human_us(s.sandbox_wait_us)
            ));
        }
        if !s.tools.is_empty() {
            let each: Vec<String> = s
                .tools
                .iter()
                .map(|c| format!("{} {}", c.name, human_us(c.round_trip_us())))
                .collect();
            l.push_str(&format!(
                "  tools {} ({})",
                human_us(s.tools_us()),
                each.join(", ")
            ));
        }
        out.push(l);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{StepTimings, ToolTiming};

    #[test]
    fn capture_collects_instead_of_printing() {
        let mut ui = Ui::new(false, false);
        ui.begin_capture();
        ui.info("one");
        ui.render(&EventKind::TextDelta { text: "two".into() });
        ui.line("three");
        ui.render(&EventKind::TextDelta {
            text: "four".into(),
        });
        assert_eq!(ui.end_capture(), "one\ntwo\nthree\nfour\n");
        let mut quiet = Ui::quiet();
        quiet.begin_capture();
        quiet.line("x");
        assert_eq!(quiet.end_capture(), "");
    }

    #[test]
    fn a_long_tool_call_says_it_is_still_running() {
        let mut ui = Ui::new(false, false);
        ui.begin_capture();
        ui.running("bash", &serde_json::json!({"command": "npm run build"}), 35);
        let text = ui.end_capture();
        assert!(
            text.contains("… bash") && text.contains("npm run build"),
            "{text}"
        );
        assert!(text.contains("still running (35s)"), "{text}");
    }

    #[test]
    fn timing_lines_name_every_mark() {
        let t = TurnTimings {
            total_us: 1_500_000,
            steps: vec![StepTimings {
                step: 1,
                start_us: 0,
                request_sent_us: Some(300),
                first_byte_us: Some(400_300),
                first_event_us: Some(400_400),
                first_token_us: Some(400_400),
                message_stop_us: Some(900_000),
                sandbox_wait_us: 250_000,
                tools: vec![ToolTiming {
                    id: "t1".into(),
                    name: "bash".into(),
                    block_stop_us: Some(880_000),
                    start_us: 1_150_100,
                    end_us: 1_152_600,
                }],
                end_us: 1_152_900,
                retries: 0,
                compaction_us: 0,
            }],
        };
        let l = timing_lines(&t);
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0],
            "turn 1.50 s  first token 400 ms (harness 0.40 ms, model 400 ms)  harness overhead \
             0.70 ms over 1 step(s)"
        );
        assert_eq!(
            l[1],
            "  step 1: 1.15 s  model 900 ms  overhead 0.70 ms  waited for sandbox 250 ms  tools \
             2.50 ms (bash 2.50 ms)"
        );
    }
}
