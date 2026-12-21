//! The context provider port: the sizing, trigger policy, compaction and outgoing request
//! view of a session.
//!
//! This is the context boundary of `docs/agent-ports.md` (port 3). The session owns the
//! canonical history and is its only writer. A [`ContextProvider`] is told about every
//! change ([`ContextProvider::on_append`]), decides what reaches inference
//! ([`ContextProvider::prepare`]) and learns from what the provider reports
//! ([`ContextProvider::on_usage`]). A [`Prepared::View`] is outgoing only: it changes the
//! next request, never the canonical history, the journal, the user messages stored in it
//! or what tools run.
//!
//! Compaction is two-phase, because its summary is inference and inference belongs to the
//! session: [`ContextProvider::plan_compaction`] picks what to keep and how to reduce it
//! (and the exact summary request, if one is needed), the session asks the model, and
//! [`ContextProvider::finish_compaction`] turns the plan and the summary into the
//! replacement history. The session journals and commits it; the provider never writes.
//!
//! [`NativeContextProvider`] is the current policy moved behind the port unchanged: the
//! window and its meter, the compaction threshold, the overflow and "nothing to compact"
//! triggers, the result cap, and the compaction transforms (cut selection, stubbing,
//! summaries, dropping).

use serde_json::Value;

use crate::engine::compact::{
    self, cut_index, drop_oldest_rounds, is_tool_results, rebuild, stub_old_results,
};
use crate::engine::context::{ContextConfig, ContextUsage, Meter};
use crate::engine::{CompactMethod, CompactReason};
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

/// Everything a [`ContextProvider`] sees when it plans one compaction.
#[derive(Debug, Clone, Copy)]
pub struct CompactionRequest<'a> {
    /// The canonical history, as it is now.
    pub history: &'a [Value],
    /// The model the limits are for.
    pub model: &'a str,
    /// The window believed for the model.
    pub window: u64,
    /// What the conversation may take: `window` minus the answer's reserve.
    pub usable: u64,
    /// Where the automatic trigger fires; `None` when it is off.
    pub compact_at: Option<u64>,
    /// How many tokens a compaction may keep verbatim.
    pub keep: u64,
    /// Tokens the conversation is estimated to carry.
    pub used: u64,
    /// The revision of the canonical history this sees.
    pub revision: u64,
    /// Why the compaction is made.
    pub reason: CompactReason,
    /// It happens inside a turn that has done something already: the work goes on after
    /// it, and the replacement says so.
    pub mid_turn: bool,
    /// The host owns compaction: plan no local transformation.
    pub compaction_disabled: bool,
}

/// The summary a [`CompactionPlan`] asks the session to get from the model: the one
/// inference a provider cannot make itself.
#[derive(Debug, Clone)]
pub struct SummaryRequest {
    /// The unmodified pre-stub history the summary covers.
    prefix: Vec<Value>,
}

impl SummaryRequest {
    /// A summary of `prefix`.
    #[must_use]
    pub fn new(prefix: Vec<Value>) -> Self {
        Self { prefix }
    }

    /// The exact request messages: what is to be summarised and the instructions, or the
    /// clipped second attempt for a prefix that does not fit the window itself.
    #[must_use]
    pub fn messages(&self, clipped: bool) -> Vec<Value> {
        compact::summary_request(&self.prefix, clipped)
    }
}

/// What a [`ContextProvider`] decided one compaction does, made before any model call.
///
/// [`ContextProvider::plan_compaction`] returns it. When it needs a summary, the session
/// asks the model for one and hands the text to [`ContextProvider::finish_compaction`],
/// which returns the replacement history.
#[derive(Debug, Clone)]
pub struct CompactionPlan {
    reason: CompactReason,
    /// The revision of the history this was planned on.
    revision: u64,
    /// The messages kept verbatim: `history[..history.len() - kept]` is what a summary
    /// covers.
    kept: usize,
    /// The method and the replacement history, for a plan that needs no summary.
    ready: Option<(CompactMethod, Vec<Value>)>,
    /// The summary to ask the model for, when one is needed.
    summary: Option<SummaryRequest>,
    /// The history as planned on (the native transforms rebuild and drop from it).
    raw: Vec<Value>,
    /// The stubbed candidate, for the fallback after a summary.
    stubbed: Option<Vec<Value>>,
    /// What the stubbed candidate was estimated to take (in the candidates' units).
    stub_tokens: Option<u64>,
    /// The conversation's size in the candidates' units, what they aim at and may take.
    original: u64,
    target: u64,
    hard_limit: u64,
    /// The estimate of the history and the provider's count, to scale estimates.
    raw_est: u64,
    before_used: u64,
    /// The compaction happens inside a turn.
    mid_turn: bool,
}

impl CompactionPlan {
    /// A plan with nothing to do: nothing worth compacting, or the host owns compaction.
    #[must_use]
    pub fn nothing(reason: CompactReason, revision: u64) -> Self {
        Self {
            reason,
            revision,
            kept: 0,
            ready: None,
            summary: None,
            raw: Vec::new(),
            stubbed: None,
            stub_tokens: None,
            original: 0,
            target: 0,
            hard_limit: 0,
            raw_est: 0,
            before_used: 0,
            mid_turn: false,
        }
    }

    /// A plan that commits `messages` with `method`, needing no summary.
    #[must_use]
    pub fn ready(
        reason: CompactReason,
        revision: u64,
        kept: usize,
        method: CompactMethod,
        messages: Vec<Value>,
    ) -> Self {
        Self {
            reason,
            revision,
            kept,
            ready: Some((method, messages)),
            summary: None,
            raw: Vec::new(),
            stubbed: None,
            stub_tokens: None,
            original: 0,
            target: 0,
            hard_limit: 0,
            raw_est: 0,
            before_used: 0,
            mid_turn: false,
        }
    }

    /// Why the compaction is made.
    #[must_use]
    pub fn reason(&self) -> CompactReason {
        self.reason
    }

    /// The revision of the history the plan was made on: a replacement of anything else
    /// is obsolete.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The messages kept verbatim from the original history.
    #[must_use]
    pub fn kept(&self) -> usize {
        self.kept
    }

    /// The method the plan commits to: the ready one, or `Summary` when a summary comes
    /// first.
    #[must_use]
    pub fn method(&self) -> Option<CompactMethod> {
        match &self.ready {
            Some((method, _)) => Some(*method),
            None => self.summary.as_ref().map(|_| CompactMethod::Summary),
        }
    }

    /// A summary must be asked for before the plan can be finished.
    #[must_use]
    pub fn needs_summary(&self) -> bool {
        self.ready.is_none() && self.summary.is_some()
    }

    /// The summary the session must ask the model for.
    #[must_use]
    pub fn summary(&self) -> Option<&SummaryRequest> {
        self.summary.as_ref()
    }

    /// Nothing can be compacted: the session reports it as before.
    #[must_use]
    pub fn is_nothing(&self) -> bool {
        self.ready.is_none() && self.summary.is_none()
    }

    /// What a candidate aims at.
    #[must_use]
    pub fn target(&self) -> u64 {
        self.target
    }

    /// The most the replacement may take.
    #[must_use]
    pub fn hard_limit(&self) -> u64 {
        self.hard_limit
    }
}

/// What a [`CompactionPlan`] produced.
#[derive(Debug, Clone)]
pub struct CompactionResult {
    messages: Option<Vec<Value>>,
    method: Option<CompactMethod>,
    kept: usize,
    error: Option<String>,
}

impl CompactionResult {
    /// The compaction can be committed: `messages` replace the conversation, reduced
    /// with `method`, keeping `kept` messages of the original history verbatim.
    #[must_use]
    pub fn done(messages: Vec<Value>, method: CompactMethod, kept: usize) -> Self {
        Self {
            messages: Some(messages),
            method: Some(method),
            kept,
            error: None,
        }
    }

    /// No candidate fits the window: the conversation is unchanged.
    #[must_use]
    pub fn failed(error: String) -> Self {
        Self {
            messages: None,
            method: None,
            kept: 0,
            error: Some(error),
        }
    }

    /// The replacement history, its method and the messages kept, or why there is none.
    pub fn committed(self) -> Result<(Vec<Value>, CompactMethod, usize), String> {
        match (self.messages, self.method) {
            (Some(messages), Some(method)) => Ok((messages, method, self.kept)),
            _ => Err(self.error.unwrap_or_default()),
        }
    }
}

/// The context policy of one session: what history reaches inference, and when it changes.
///
/// The session owns the canonical history and is its only writer. The provider never
/// changes it: [`Self::on_append`] receives it read-only, [`Self::prepare`] may return an
/// outgoing view, [`Self::plan_compaction`] proposes a reduction and [`Self::on_commit`]
/// adopts a change the session acknowledged. A provider cannot publish events, call tools
/// or grant itself memory access; the summary a compaction needs is inference, and the
/// session makes it.
pub trait ContextProvider: Send {
    /// The canonical history changed: from `group.position` on it is `group.messages`.
    /// Called after every change, rewrites and truncations included.
    fn on_append(&mut self, group: AppendedGroup<'_>);

    /// Decide what to send for one request, given the history and the limits of the
    /// moment. Called before every model request of a turn, and before a requested or
    /// overflow compaction.
    fn prepare(&mut self, req: PrepareRequest<'_>) -> Prepared;

    /// Plan one compaction: how much of the history to keep verbatim, which reduction to
    /// try (stubbing, a summary, dropping) and, if a summary is needed, the exact request
    /// for it. Called once [`Self::prepare`] asked for a compaction. Pure: no events, no
    /// tools, no history changes.
    fn plan_compaction(&mut self, req: CompactionRequest<'_>) -> CompactionPlan {
        CompactionPlan::nothing(req.reason, req.revision)
    }

    /// Carry out a plan: the history that replaces the conversation, the method that made
    /// it and the messages kept, or why no candidate fits. `summary` is the model's answer
    /// when the plan asked for one ([`Self::plan_compaction`]).
    fn finish_compaction(
        &mut self,
        plan: CompactionPlan,
        summary: Option<&str>,
    ) -> CompactionResult {
        let _ = (plan, summary);
        CompactionResult::failed("the context provider does not compact".to_owned())
    }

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

    /// An estimate of `messages` in the provider's units: scaled up to the provider's
    /// count when it counted more than the raw estimate, plain estimates otherwise.
    fn scaled(&self, messages: &[Value], raw_est: u64, before_used: u64) -> u64 {
        scaled_estimate(self.meter.estimate(messages), raw_est, before_used)
    }

    /// The last resort: drop the oldest rounds of the stubbed (or original) history.
    fn drop_candidate(&self, plan: &CompactionPlan, why: Option<&str>) -> CompactionResult {
        let (raw_est, before_used) = (plan.raw_est, plan.before_used);
        let estimate = |m: &[Value]| self.scaled(m, raw_est, before_used);
        let base = plan.stubbed.as_deref().unwrap_or(&plan.raw);
        match drop_oldest_rounds(
            base,
            plan.target,
            plan.hard_limit,
            plan.original,
            plan.mid_turn,
            estimate,
        ) {
            Some(messages) => CompactionResult::done(messages, CompactMethod::Dropped, plan.kept),
            None => CompactionResult::failed(match why {
                Some(why) => format!("{why}; the remaining conversation does not fit"),
                None => "the remaining conversation does not fit".to_owned(),
            }),
        }
    }
}

/// How much of the compaction threshold a candidate aims at.
const POST_COMPACT_TARGET_PCT: u128 = 60;

fn post_compact_target(tokens: u64) -> u64 {
    (u128::from(tokens) * POST_COMPACT_TARGET_PCT / 100) as u64
}

fn scaled_estimate(est: u64, raw_est: u64, before_used: u64) -> u64 {
    if before_used > raw_est && raw_est > 0 {
        let scaled = u128::from(est) * u128::from(before_used) / u128::from(raw_est);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    } else {
        est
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

    fn plan_compaction(&mut self, req: CompactionRequest<'_>) -> CompactionPlan {
        if req.compaction_disabled {
            return CompactionPlan::nothing(req.reason, req.revision);
        }
        // Asked for, or the provider says it does not fit whatever the meter says: compact
        // also a conversation that is far from the threshold.
        let mut keep = req.keep;
        if req.reason != CompactReason::Auto {
            keep = keep.min(req.used / 4);
        }
        let raw = req.history;
        let Some(k) = cut_index(raw, keep) else {
            return CompactionPlan::nothing(req.reason, req.revision);
        };
        let raw_est = self.meter.estimate(raw);
        // Candidates are measured in the units of `original`: estimates scaled up to the
        // provider's count when it counted more, plain estimates when it counted less.
        // Limits taken from the conversation's own size use the same units, so a provider
        // count below the estimate cannot make stubbing look insufficient.
        let original = raw_est.max(req.used);
        let (hard_limit, target) = match req.reason {
            CompactReason::Auto => {
                // Only `prepare` proposes an automatic compaction, and only when the
                // trigger is on.
                let Some(threshold) = req.compact_at else {
                    return CompactionPlan::nothing(req.reason, req.revision);
                };
                (threshold, post_compact_target(threshold))
            }
            CompactReason::Overflow => (
                req.usable.min(original.saturating_sub(1)),
                req.usable.min(post_compact_target(original)),
            ),
            CompactReason::Manual => (original.saturating_sub(1), post_compact_target(original)),
        };
        let stub_end = if req.reason != CompactReason::Overflow
            && k == raw.len()
            && raw.last().is_some_and(is_tool_results)
        {
            k.saturating_sub(2)
        } else {
            k
        };
        let stubbed = stub_old_results(raw, stub_end).map(|stub| stub.messages);
        let stub_tokens = stubbed
            .as_deref()
            .map(|m| self.scaled(m, raw_est, req.used));
        let stub_fits = stub_tokens.is_some_and(|n| n <= target && n < original);
        let (ready, stubbed, summary) = match stubbed {
            Some(stub) if stub_fits => (Some((CompactMethod::Stubbed, stub)), None, None),
            stubbed => (None, stubbed, Some(SummaryRequest::new(raw[..k].to_vec()))),
        };
        CompactionPlan {
            reason: req.reason,
            revision: req.revision,
            kept: raw.len() - k,
            ready,
            summary,
            raw: raw.to_vec(),
            stubbed,
            stub_tokens,
            original,
            target,
            hard_limit,
            raw_est,
            before_used: req.used,
            mid_turn: req.mid_turn,
        }
    }

    fn finish_compaction(
        &mut self,
        plan: CompactionPlan,
        summary: Option<&str>,
    ) -> CompactionResult {
        if let Some((method, messages)) = plan.ready {
            return CompactionResult::done(messages, method, plan.kept);
        }
        if plan.summary.is_none() {
            return CompactionResult::failed("nothing to compact".to_owned());
        }
        let (raw_est, before_used) = (plan.raw_est, plan.before_used);
        let estimate = |m: &[Value]| self.scaled(m, raw_est, before_used);
        let stub_fits = plan
            .stub_tokens
            .is_some_and(|n| n <= plan.hard_limit && n < plan.original);
        if let Some(text) = summary {
            let cut = plan.raw.len().saturating_sub(plan.kept);
            let candidate = rebuild(&plan.raw, cut, text, plan.mid_turn);
            if estimate(&candidate) <= plan.hard_limit {
                return CompactionResult::done(candidate, CompactMethod::Summary, plan.kept);
            }
            // The summary came back too long, but the stubbed conversation fits: keep all
            // the prose rather than drop rounds.
            if stub_fits {
                return CompactionResult::done(
                    plan.stubbed.expect("estimated stub candidate"),
                    CompactMethod::Stubbed,
                    plan.kept,
                );
            }
            return self
                .drop_candidate(&plan, Some("the summarised conversation exceeds the limit"));
        }
        if stub_fits {
            return CompactionResult::done(
                plan.stubbed.expect("estimated stub candidate"),
                CompactMethod::Stubbed,
                plan.kept,
            );
        }
        self.drop_candidate(&plan, None)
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

    fn user(t: &str) -> Value {
        json!({"role": "user", "content": t})
    }

    fn call(id: &str) -> Value {
        json!({"role": "assistant", "content": [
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

    /// A prompt, `n` rounds of (call, 3 kB result), and an answer.
    fn rounds(n: usize) -> Vec<Value> {
        let mut m = vec![user("go")];
        for i in 0..n {
            m.push(call(&format!("t{i}")));
            m.push(result(&format!("t{i}"), 3_000));
        }
        m.push(said("done"));
        m
    }

    /// Many large messages, none of them tool results: stubbing changes nothing.
    fn prose(n: usize) -> Vec<Value> {
        let mut m = vec![user("the task")];
        for i in 0..n {
            m.push(said(&format!("{i} {}", "a".repeat(3_000))));
            m.push(user(&format!("{i} {}", "u".repeat(3_000))));
        }
        m
    }

    fn compaction(history: &[Value], reason: CompactReason) -> CompactionRequest<'_> {
        CompactionRequest {
            history,
            model: "claude-sonnet-5-5",
            window: 200_000,
            usable: 180_000,
            compact_at: Some(72_000),
            keep: 18_000,
            used: 0,
            revision: 4,
            reason,
            mid_turn: false,
            compaction_disabled: false,
        }
    }

    #[test]
    fn planning_prefers_the_stub_when_it_fits_without_a_summary() {
        let mut p = native();
        let h = rounds(4);
        let plan = p.plan_compaction(compaction(&h, CompactReason::Manual));
        assert!(!plan.is_nothing());
        assert!(!plan.needs_summary());
        assert_eq!(plan.method(), Some(CompactMethod::Stubbed));
        assert_eq!(plan.reason(), CompactReason::Manual);
        assert_eq!(plan.revision(), 4);
        let (messages, method, kept) = p
            .finish_compaction(plan, None)
            .committed()
            .expect("the stub fits");
        assert_eq!(method, CompactMethod::Stubbed);
        // Every message stayed, with the old results stubbed: none kept verbatim.
        assert_eq!(kept, 0);
        assert_eq!(messages.len(), h.len());
        assert!(
            serde_json::to_string(&messages)
                .unwrap()
                .contains("[tool result stubbed:")
        );
    }

    #[test]
    fn planning_asks_for_a_summary_over_the_unmodified_history_when_stubbing_is_not_enough() {
        let mut p = native();
        let mut h = rounds(4);
        h.push(said(&"z".repeat(60_000)));
        let plan = p.plan_compaction(compaction(&h, CompactReason::Manual));
        assert!(plan.needs_summary());
        assert_eq!(plan.method(), Some(CompactMethod::Summary));
        let summary = plan.summary().expect("a summary is planned");
        // The request is the original history, not the stubbed candidate, then the
        // instructions: the prior request's cached prefix stays warm.
        let full = summary.messages(false);
        assert_eq!(full[..h.len()], h[..]);
        assert_eq!(full.last().unwrap()["content"], compact::COMPACT_PROMPT);
        assert!(
            serde_json::to_string(&full)
                .unwrap()
                .contains(&"x".repeat(3_000))
        );
        // The clipped second attempt is built from the same prefix.
        assert_eq!(summary.messages(true).len(), h.len() + 1);
        let (messages, method, _) = p
            .finish_compaction(plan, Some("1. Task: go."))
            .committed()
            .expect("the summary fits");
        assert_eq!(method, CompactMethod::Summary);
        assert!(
            messages[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with(compact::SUMMARY_OPEN)
        );
    }

    #[test]
    fn finishing_falls_back_to_dropping_when_the_summary_does_not_fit() {
        let mut p = native();
        let h = prose(12);
        let plan = p.plan_compaction(compaction(&h, CompactReason::Manual));
        assert!(plan.needs_summary());
        let too_long = "oversized ".repeat(12_000);
        let (messages, method, _) = p
            .finish_compaction(plan, Some(&too_long))
            .committed()
            .expect("dropping makes room");
        assert_eq!(method, CompactMethod::Dropped);
        assert!(
            messages[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("<dropped_history>")
        );
    }

    #[test]
    fn a_mid_turn_replacement_ends_with_the_note_to_continue() {
        let mut p = native();
        let h = prose(4);
        let mut req = compaction(&h, CompactReason::Auto);
        req.mid_turn = true;
        let plan = p.plan_compaction(req);
        let (messages, method, _) = p
            .finish_compaction(plan, Some("S"))
            .committed()
            .expect("the summary fits");
        assert_eq!(method, CompactMethod::Summary);
        let last = messages.last().unwrap()["content"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(last["text"], compact::CONTINUE_NOTE);
    }

    #[test]
    fn nothing_is_planned_for_a_conversation_too_short_to_summarise() {
        let mut p = native();
        for h in [Vec::new(), vec![user("hi")]] {
            let plan = p.plan_compaction(compaction(&h, CompactReason::Manual));
            assert!(plan.is_nothing());
            assert_eq!(plan.method(), None);
            assert!(!plan.needs_summary());
        }
    }

    #[test]
    fn host_owned_compaction_plans_nothing() {
        let mut p = native();
        let h = rounds(4);
        let mut req = compaction(&h, CompactReason::Overflow);
        req.compaction_disabled = true;
        assert!(p.plan_compaction(req).is_nothing());
    }
}
