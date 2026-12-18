//! The context provider port: the sizing, trigger policy and outgoing request view of a
//! session.
//!
//! This is the context boundary of `docs/agent-ports.md` (port 3). The session owns the
//! canonical history and is its only writer. A [`ContextProvider`] is told about every
//! change ([`ContextProvider::on_append`]), decides what reaches inference
//! ([`ContextProvider::prepare`]) and learns from what the provider reports
//! ([`ContextProvider::on_usage`]). A [`Prepared::View`] is outgoing only: it changes the
//! next request, never the canonical history, the journal, the user messages stored in it
//! or what tools run.
//!
//! [`NativeContextProvider`] is the current policy moved behind the port unchanged: the
//! window and its meter, the compaction threshold, the overflow and "nothing to compact"
//! triggers, and the result cap. The compaction transforms themselves (selecting a cut,
//! the summary call, stubbing, dropping) are still in [`crate::engine`] for now.

use serde_json::Value;

use crate::engine::CompactReason;
use crate::engine::context::{ContextConfig, ContextUsage, Meter};
use crate::llm::Usage;

/// What a turn that overflows the window says when compaction is owned by the host.
pub const HOST_COMPACTION_FULL: &str = "the conversation does not fit the model's context window, \
    and compaction is owned by the host. Nothing was removed: what this turn did is kept.";

/// A completed group of messages as the canonical history now holds it.
///
/// The session calls [`ContextProvider::on_append`] after every change: the history from
/// `position` on is exactly `messages`, everything before it is unchanged. An empty group
/// is a truncation (a rollback, a reset): the history was cut to `position`.
#[derive(Debug, Clone, Copy)]
pub struct AppendedGroup<'a> {
    /// Where the group starts in the canonical history.
    pub position: usize,
    /// The canonical history from `position` on. Read-only: the provider never changes it.
    pub messages: &'a [Value],
}

/// Why a request is prepared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareReason {
    /// A model request: the trigger policy decides whether room must be made first.
    Request,
    /// Make room now, for this reason: the host asked ([`CompactReason::Manual`]), the
    /// provider refused the request as too long ([`CompactReason::Overflow`]), or the
    /// session knows the automatic trigger is due ([`CompactReason::Auto`]).
    Compact(CompactReason),
}

/// Everything a [`ContextProvider`] sees when it prepares one request.
#[derive(Debug, Clone, Copy)]
pub struct PrepareRequest<'a> {
    /// The canonical history, as it is now.
    pub history: &'a [Value],
    /// The model the request is for.
    pub model: &'a str,
    /// The window believed for the model.
    pub window: u64,
    /// What the conversation may take: `window` minus the answer's reserve.
    pub usable: u64,
    /// Where the automatic trigger fires; `None` when it is off.
    pub compact_at: Option<u64>,
    /// How many tokens a compaction may keep verbatim.
    pub keep: u64,
    /// Tokens the next request is estimated to carry.
    pub used: u64,
    /// The revision of the canonical history this sees (see [`ContextProvider::on_commit`]).
    pub revision: u64,
    /// Why the request is prepared.
    pub reason: PrepareReason,
    /// The host owns compaction: propose no local transformation, on overflow too.
    pub compaction_disabled: bool,
    /// The window the provider states for the model, if it does (it comes first when a
    /// smaller one was not learned from an overflow).
    pub stated_window: Option<u64>,
}

/// What a [`ContextProvider`] decided for one request.
#[derive(Debug, Clone, PartialEq)]
pub enum Prepared {
    /// Send the canonical history as it is.
    AsIs,
    /// Send this view instead. Outgoing only: the canonical history, the journal, stored
    /// user messages and tool execution do not change.
    View(Vec<Value>),
    /// Make room first, for this reason.
    Compact { reason: CompactReason },
    /// Nothing can be sent, with why: the session reports it in its own outcome.
    CannotFit { message: String },
}

/// The context policy of one session: what history reaches inference, and when it changes.
///
/// The session owns the canonical history and is its only writer. The provider never
/// changes it: [`Self::on_append`] receives it read-only, [`Self::prepare`] may return an
/// outgoing view, and [`Self::on_commit`] adopts a change the session acknowledged. A
/// provider cannot publish events, call tools or grant itself memory access.
pub trait ContextProvider: Send {
    /// The canonical history changed: from `group.position` on it is `group.messages`.
    /// Called after every change, rewrites and truncations included.
    fn on_append(&mut self, group: AppendedGroup<'_>);

    /// Decide what to send for one request, given the history and the limits of the
    /// moment. Called before every model request of a turn, and before a requested or
    /// overflow compaction.
    fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared;

    /// A model response arrived: `usage` covers the first `covers` messages of the history
    /// (`None` for a request that was not the conversation itself, such as the summary
    /// request). Learn the provider's sizing from it; the session keeps the accounting.
    fn on_usage(&mut self, model: &str, usage: &Usage, covers: Option<usize>);

    /// The session committed a new history at `revision`: adopt it. Anything prepared for
    /// an older revision is obsolete.
    fn on_commit(&mut self, revision: u64);

    /// A compaction this provider proposed produced nothing (there was nothing to compact,
    /// or it failed): the conversation is unchanged. The automatic trigger is off until
    /// the next turn.
    fn on_compaction_failed(&mut self) {}

    /// The model reported that its context window was exceeded (or cut the answer where
    /// the window ended): make room before the next request whatever the estimate says.
    fn on_window_exceeded(&mut self) {}

    /// A turn is starting.
    fn begin_turn(&mut self) {}

    /// The tokens `history` would take, estimated independently of the last provider count
    /// (for measuring a candidate history).
    fn estimate(&self, history: &[Value]) -> u64;

    /// The conversation was forgotten (its history is cleared).
    fn reset(&mut self);

    /// The session is closing: release what the provider holds.
    fn close(&mut self);

    /// How full the window is with `history`.
    fn usage(&self, history: &[Value], model: &str, stated: Option<u64>) -> ContextUsage;

    /// The most bytes each of `calls` tool results of one response may take when the
    /// conversation already takes `used` tokens.
    fn result_cap(&self, window: u64, used: u64, calls: usize) -> usize;
}

/// The current context policy: [`ContextConfig`], its meter, and the trigger state the
/// turn loop used to hold.
#[derive(Debug)]
pub struct NativeContextProvider {
    cfg: ContextConfig,
    meter: Meter,
    /// No more automatic compaction in this turn: one failed, or found nothing to do.
    auto_off: bool,
    /// Compact before the next request whatever the meter says (the model stopped because
    /// its window was full).
    force_compact: bool,
}

impl NativeContextProvider {
    /// The provider of a session with `system` and `tools` (what the meter counts besides
    /// the messages).
    #[must_use]
    pub fn new(cfg: ContextConfig, system: &str, tools: &[Value]) -> Self {
        Self {
            meter: Meter::new(system, tools),
            cfg,
            auto_off: false,
            force_compact: false,
        }
    }
}

impl ContextProvider for NativeContextProvider {
    fn on_append(&mut self, group: AppendedGroup<'_>) {
        // The session's history is the canonical one: nothing is mirrored here. A
        // truncation invalidates the last count, as a rollback always did.
        if group.messages.is_empty() {
            self.meter.forget();
        }
    }

    fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared {
        match req.reason {
            PrepareReason::Compact(reason) => {
                if req.compaction_disabled {
                    return Prepared::CannotFit {
                        message: HOST_COMPACTION_FULL.to_owned(),
                    };
                }
                if reason == CompactReason::Overflow {
                    // The provider refused a request the window was believed to fit:
                    // believe it from now on.
                    self.meter
                        .learn_overflow(&self.cfg, req.model, req.stated_window, req.used);
                }
                Prepared::Compact { reason }
            }
            PrepareReason::Request => {
                if req.compaction_disabled {
                    return Prepared::AsIs;
                }
                let due = self.force_compact
                    || (!self.auto_off && req.compact_at.is_some_and(|at| req.used >= at));
                if !due {
                    return Prepared::AsIs;
                }
                let reason = if self.force_compact {
                    CompactReason::Overflow
                } else {
                    CompactReason::Auto
                };
                self.force_compact = false;
                Prepared::Compact { reason }
            }
        }
    }

    fn on_usage(&mut self, _model: &str, usage: &Usage, covers: Option<usize>) {
        if let Some(messages) = covers {
            self.meter.observe(usage, messages);
        }
    }

    fn on_commit(&mut self, _revision: u64) {
        // The new history is not the one the last count was taken over.
        self.meter.forget();
    }

    fn on_compaction_failed(&mut self) {
        self.auto_off = true;
    }

    fn on_window_exceeded(&mut self) {
        self.force_compact = true;
    }

    fn begin_turn(&mut self) {
        self.auto_off = false;
    }

    fn estimate(&self, history: &[Value]) -> u64 {
        self.meter.estimate(history)
    }

    fn reset(&mut self) {
        // As before: the trigger state is the turn's, and a reset happens between turns.
        self.meter.forget();
    }

    fn close(&mut self) {}

    fn usage(&self, history: &[Value], model: &str, stated: Option<u64>) -> ContextUsage {
        ContextUsage {
            used: self.meter.used(history),
            window: self.meter.window(&self.cfg, model, stated),
        }
    }

    fn result_cap(&self, window: u64, used: u64, calls: usize) -> usize {
        self.cfg.result_cap(window, used, calls)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request<'a>(history: &'a [Value], reason: PrepareReason) -> PrepareRequest<'a> {
        PrepareRequest {
            history,
            model: "claude-sonnet-5-5",
            window: 200_000,
            usable: 180_000,
            compact_at: Some(72_000),
            keep: 18_000,
            used: 0,
            revision: 1,
            reason,
            compaction_disabled: false,
            stated_window: None,
        }
    }

    fn native() -> NativeContextProvider {
        NativeContextProvider::new(ContextConfig::default(), "sys", &[])
    }

    fn history() -> Vec<Value> {
        vec![json!({"role": "user", "content": "go"})]
    }

    fn compacts(p: &mut NativeContextProvider, r: PrepareRequest<'_>, want: CompactReason) -> bool {
        matches!(p.prepare(r), Prepared::Compact { reason } if reason == want)
    }

    #[test]
    fn the_automatic_trigger_fires_at_the_threshold_until_it_is_turned_off() {
        let mut p = native();
        let h = history();
        let mut r = request(&h, PrepareReason::Request);
        r.used = 71_999;
        assert_eq!(p.prepare(r), Prepared::AsIs);
        r.used = 72_000;
        assert!(compacts(&mut p, r, CompactReason::Auto));
        // Still due on the next request: only a failed compaction turns it off.
        assert!(compacts(&mut p, r, CompactReason::Auto));
        p.on_compaction_failed();
        assert_eq!(p.prepare(r), Prepared::AsIs);
        // A new turn arms it again.
        p.begin_turn();
        assert!(compacts(&mut p, r, CompactReason::Auto));
        // No threshold configured (compaction disabled by percentage): never automatic.
        let mut off = request(&h, PrepareReason::Request);
        off.compact_at = None;
        off.used = 1_000_000;
        assert_eq!(p.prepare(off), Prepared::AsIs);
    }

    #[test]
    fn a_window_the_model_reports_exceeded_forces_one_compaction() {
        let mut p = native();
        let h = history();
        let mut r = request(&h, PrepareReason::Request);
        r.used = 0;
        assert_eq!(p.prepare(r), Prepared::AsIs);
        p.on_window_exceeded();
        assert!(compacts(&mut p, r, CompactReason::Overflow));
        // Forced once: the next request is judged by the meter again.
        assert_eq!(p.prepare(r), Prepared::AsIs);
    }

    #[test]
    fn host_owned_compaction_proposes_nothing_not_even_on_overflow() {
        let mut p = native();
        let h = history();
        let mut r = request(&h, PrepareReason::Request);
        r.compaction_disabled = true;
        r.used = 1_000_000;
        assert_eq!(p.prepare(r), Prepared::AsIs);
        let mut r = request(&h, PrepareReason::Compact(CompactReason::Overflow));
        r.compaction_disabled = true;
        r.used = 1_000_000;
        assert_eq!(
            p.prepare(r),
            Prepared::CannotFit {
                message: HOST_COMPACTION_FULL.to_owned()
            }
        );
        // A host-owned exchange is not a reason to learn a smaller window.
        assert_eq!(p.usage(&h, "claude-sonnet-5-5", None).window, 200_000);
    }

    #[test]
    fn usage_learning_and_overflow_learning_shape_the_window() {
        let mut p = native();
        let mut h = history();
        assert_eq!(p.usage(&h, "kimi-k3", None).window, 128_000);
        // The provider counted 5000 prompt tokens (cached ones included) and 200 of answer.
        let usage = Usage {
            input_tokens: 1_000,
            cache_read_input_tokens: 3_500,
            cache_creation_input_tokens: 500,
            output_tokens: 200,
            cost_nanousd: None,
        };
        h.push(json!({"role": "assistant", "content": "answer"}));
        p.on_usage("kimi-k3", &usage, Some(h.len()));
        assert_eq!(p.usage(&h, "kimi-k3", None).used, 5_200);
        // A request that was not the conversation (the summary): nothing learned.
        p.on_usage("kimi-k3", &usage, None);
        assert_eq!(p.usage(&h, "kimi-k3", None).used, 5_200);
        // The provider refused a request believed to fit: believe it, for that model.
        let mut r = request(&h, PrepareReason::Compact(CompactReason::Overflow));
        r.model = "kimi-k3";
        r.used = 60_000;
        assert_eq!(
            p.prepare(r),
            Prepared::Compact {
                reason: CompactReason::Overflow
            }
        );
        assert_eq!(p.usage(&h, "kimi-k3", None).window, 60_000);
        assert_eq!(p.usage(&h, "claude-sonnet-5-5", None).window, 200_000);
        // A committed rewrite drops the old count: the estimate is in charge again.
        p.on_commit(2);
        assert_eq!(p.usage(&h, "kimi-k3", None).used, p.estimate(&h));
    }

    #[test]
    fn a_truncation_forgets_the_last_count_and_the_result_cap_is_the_configured_one() {
        let mut p = native();
        let h = history();
        let usage = Usage {
            input_tokens: 1_000,
            ..Usage::default()
        };
        p.on_usage("claude-sonnet-5-5", &usage, Some(1));
        assert_eq!(p.usage(&h, "claude-sonnet-5-5", None).used, 1_000);
        // A rollback: the history was cut (an empty group).
        p.on_append(AppendedGroup {
            position: 0,
            messages: &[],
        });
        assert_eq!(p.usage(&h, "claude-sonnet-5-5", None).used, p.estimate(&h));
        let cfg = ContextConfig::default();
        assert_eq!(
            p.result_cap(200_000, 20_000, 3),
            cfg.result_cap(200_000, 20_000, 3)
        );
    }
}
