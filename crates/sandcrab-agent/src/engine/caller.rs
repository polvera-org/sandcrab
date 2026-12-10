//! Tool calls the caller runs ([`EngineConfig::caller_tools`](super::EngineConfig)): the
//! engine announces them ([`EventKind::ToolCallWaiting`](super::EventKind)) and waits for
//! the answer ([`Op::ToolResult`](super::Op)) instead of sending them to the sandbox.
//!
//! The waiting calls of the running turn are held in [`PendingCallerCalls`]: the turn puts
//! a call in before it announces it, the engine task takes it out when the answer comes,
//! and a call that stops waiting (answered, timed out, cancelled, dropped) is never left
//! in it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::oneshot;

use super::exec::CancelToken;
use crate::tools::ToolOutcome;

/// What the caller answered for one call.
#[derive(Debug)]
pub(crate) struct CallerAnswer {
    pub(crate) output: Value,
    pub(crate) is_error: bool,
}

/// The caller tool calls waiting for an answer, by call id.
#[derive(Debug, Default)]
pub(crate) struct PendingCallerCalls {
    calls: Mutex<HashMap<String, (u64, oneshot::Sender<CallerAnswer>)>>,
    next: Mutex<u64>,
    /// Answers taken by a call that was dropped before it read them (its task aborted by
    /// a forced stop), by call id: the turn uses them as the results ([`Self::take_left`]).
    left: Mutex<HashMap<String, CallerAnswer>>,
}

/// Why an answer was not taken.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NotWaiting;

impl PendingCallerCalls {
    /// Wait for the answer of call `id`. `None` when a call with this id is already
    /// waiting. The call stops waiting when the [`Waiting`] drops.
    pub(crate) fn wait(self: &Arc<Self>, id: &str) -> Option<Waiting> {
        let mut calls = self.calls.lock().expect("lock");
        if calls.contains_key(id) {
            return None;
        }
        let key = {
            let mut next = self.next.lock().expect("lock");
            *next += 1;
            *next
        };
        let (tx, rx) = oneshot::channel();
        calls.insert(id.to_owned(), (key, tx));
        // A new call with this id: an answer an old one left is not for it.
        self.left.lock().expect("lock").remove(id);
        Some(Waiting {
            pending: self.clone(),
            id: id.to_owned(),
            key,
            rx,
        })
    }

    /// Hand `answer` to the call `id` that waits for it.
    pub(crate) fn answer(&self, id: &str, answer: CallerAnswer) -> Result<(), NotWaiting> {
        let Some((_, tx)) = self.calls.lock().expect("lock").remove(id) else {
            return Err(NotWaiting);
        };
        // The call stopped waiting between the two (its timeout, a cancel): not taken.
        tx.send(answer).map_err(|_| NotWaiting)
    }

    /// Validate and deliver under the same lock used by timeout and drop.
    pub(crate) fn answer_batch(
        &self,
        answers: Vec<(String, CallerAnswer)>,
    ) -> Result<(), Vec<String>> {
        let mut calls = self.calls.lock().expect("lock");
        let mut seen = std::collections::HashSet::new();
        let mut invalid = Vec::new();
        for (id, _) in &answers {
            if !seen.insert(id) || calls.get(id).is_none_or(|(_, tx)| tx.is_closed()) {
                invalid.push(id.clone());
            }
        }
        if !invalid.is_empty() {
            return Err(invalid);
        }
        for (id, answer) in answers {
            let (_, tx) = calls.remove(&id).expect("validated waiting call");
            tx.send(answer)
                .expect("receiver closes under the calls lock");
        }
        Ok(())
    }

    /// The answer the dropped call `id` took and never read, if any.
    pub(crate) fn take_left(&self, id: &str) -> Option<CallerAnswer> {
        self.left.lock().expect("lock").remove(id)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.calls.lock().expect("lock").len()
    }
}

/// One call waiting for its answer. Dropping it takes the call out of the pending ones;
/// an answer it was handed and never read is kept for [`PendingCallerCalls::take_left`].
#[derive(Debug)]
pub(crate) struct Waiting {
    pending: Arc<PendingCallerCalls>,
    id: String,
    key: u64,
    rx: oneshot::Receiver<CallerAnswer>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut calls = self.pending.calls.lock().expect("lock");
        if calls.get(&self.id).is_some_and(|(k, _)| *k == self.key) {
            calls.remove(&self.id);
        }
        drop(calls);
        // Closed first, so an answer is either in now or refused ([`PendingCallerCalls::answer`]).
        self.rx.close();
        if let Ok(answer) = self.rx.try_recv() {
            self.pending
                .left
                .lock()
                .expect("lock")
                .insert(self.id.clone(), answer);
        }
    }
}

pub(crate) const TIMEOUT_CODE: &str = "caller_tool_timeout";

const CANCELLED: &str = "the user interrupted the turn while this tool call waited for its \
    answer; no answer was taken (whether the caller ran it is not known)";

/// The result of a caller tool call: its answer, or an error when none came within
/// `timeout` or the turn was cancelled first. An answer is the result exactly when
/// [`PendingCallerCalls::answer`] took it.
pub(crate) async fn answer_of(
    waiting: Waiting,
    cancel: CancelToken,
    timeout: Duration,
    call: (&str, &str, Value),
) -> ToolOutcome {
    answer_of_with(waiting, cancel, timeout, call, |_| {}).await
}

/// Where [`answer_of_with`] lets a test answer, as an answer racing the timeout or cancel
/// would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gap {
    /// The wait picked its outcome; the call still waits.
    Decided,
    /// The outcome is final; the call has not stopped waiting yet.
    Settled,
}

/// [`answer_of`], running `gap` at each [`Gap`].
async fn answer_of_with(
    mut waiting: Waiting,
    cancel: CancelToken,
    timeout: Duration,
    (id, name, input): (&str, &str, Value),
    mut gap: impl FnMut(Gap),
) -> ToolOutcome {
    let start = Instant::now();
    let got = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(("interrupted", CANCELLED.to_owned())),
        r = &mut waiting.rx => r.map_err(|_| {
            ("internal_error", "the wait for this tool call's answer ended in the harness".to_owned())
        }),
        () = tokio::time::sleep(timeout) => Err((
            TIMEOUT_CODE,
            format!(
                "no answer came for this tool call within {} s; whether the caller ran it is not known",
                timeout.as_secs_f64()
            ),
        )),
    };
    gap(Gap::Decided);
    // An answer can land after the wait picked the timeout or cancel and before the call
    // stops waiting. Closing the receiver makes any later one refused (the caller gets an
    // error); one already in was reported taken, so it is the result.
    let got = got.or_else(|e| {
        let _calls = waiting.pending.calls.lock().expect("lock");
        waiting.rx.close();
        waiting.rx.try_recv().map_err(|_| e)
    });
    gap(Gap::Settled);
    drop(waiting);
    let mut o = match got {
        Ok(a) => ToolOutcome::from_caller(id, name, input, a.output, a.is_error, start.elapsed()),
        Err((code, msg)) => ToolOutcome::harness_error(id, name, input, code, &msg),
    };
    o.elapsed = start.elapsed();
    o
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(v: Value) -> CallerAnswer {
        CallerAnswer {
            output: v,
            is_error: false,
        }
    }

    #[test]
    fn a_call_leaves_the_pending_ones_however_it_stops_waiting() {
        let p = Arc::new(PendingCallerCalls::default());
        let w = p.wait("c1").unwrap();
        // One waiting call per id.
        assert!(p.wait("c1").is_none());
        assert_eq!(p.len(), 1);
        drop(w);
        assert_eq!(p.len(), 0);
        assert_eq!(p.answer("c1", answer(json!(1))), Err(NotWaiting));

        // Answered: the second answer finds nothing.
        let w = p.wait("c2").unwrap();
        assert_eq!(p.answer("c2", answer(json!(2))), Ok(()));
        assert_eq!(p.answer("c2", answer(json!(3))), Err(NotWaiting));
        drop(w);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn an_old_wait_does_not_take_out_a_new_call_with_the_same_id() {
        let p = Arc::new(PendingCallerCalls::default());
        let old = p.wait("c1").unwrap();
        assert_eq!(p.answer("c1", answer(json!(1))), Ok(()));
        let new = p.wait("c1").unwrap();
        drop(old);
        assert_eq!(p.len(), 1);
        drop(new);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn an_answer_a_dropped_call_never_read_is_left_for_the_turn() {
        let p = Arc::new(PendingCallerCalls::default());
        // Dropped with its answer in (its task aborted): the answer is left, once.
        let w = p.wait("c1").unwrap();
        assert_eq!(p.answer("c1", answer(json!("taken"))), Ok(()));
        drop(w);
        assert_eq!(p.len(), 0);
        assert_eq!(p.take_left("c1").map(|a| a.output), Some(json!("taken")));
        assert!(p.take_left("c1").is_none());
        // Dropped with no answer: nothing left, and a later answer is refused.
        drop(p.wait("c2").unwrap());
        assert!(p.take_left("c2").is_none());
        assert_eq!(p.answer("c2", answer(json!(2))), Err(NotWaiting));
        // A new call with the id of an old one does not get the old one's answer.
        let w = p.wait("c3").unwrap();
        assert_eq!(p.answer("c3", answer(json!("old"))), Ok(()));
        drop(w);
        let _new = p.wait("c3").unwrap();
        assert!(p.take_left("c3").is_none());
    }

    fn call() -> (&'static str, &'static str, Value) {
        ("c1", "ask", json!({}))
    }

    /// The wait of call `c1` ends by `cancel` (else by a zero timeout), and an answer lands
    /// at `at`. Returns what the caller was told and the call's result.
    async fn race(cancel: bool, at: Gap) -> (Result<(), NotWaiting>, ToolOutcome) {
        let p = Arc::new(PendingCallerCalls::default());
        let w = p.wait("c1").unwrap();
        let source = super::super::exec::CancelSource::new();
        let timeout = if cancel {
            source.cancel();
            Duration::from_secs(300)
        } else {
            Duration::ZERO
        };
        let mut taken = None;
        let o = answer_of_with(w, source.token(), timeout, call(), |gap| {
            if gap == at {
                taken = Some(p.answer("c1", answer(json!("raced"))));
            }
        })
        .await;
        assert_eq!(p.len(), 0);
        // Once the wait is over, an answer is refused.
        assert_eq!(p.answer("c1", answer(json!(2))), Err(NotWaiting));
        (taken.expect("the gap was reached"), o)
    }

    /// Taken answer = result; refused answer = the timeout or cancel error. Never taken and lost.
    fn assert_kept_or_refused(taken: Result<(), NotWaiting>, o: &ToolOutcome, code: &str) {
        match taken {
            Ok(()) => {
                assert!(!o.is_error, "a taken answer was dropped: {}", o.output);
                assert_eq!(o.output, json!("raced"));
            }
            Err(NotWaiting) => {
                assert!(o.is_error);
                assert_eq!(o.output["error"]["code"], code);
            }
        }
    }

    #[tokio::test]
    async fn expired_batch_leaves_other_answers_waiting() {
        let p = Arc::new(PendingCallerCalls::default());
        let expired = p.wait("c1").unwrap();
        let mut live = p.wait("live").unwrap();
        let cancel = super::super::exec::CancelSource::new();
        let batch = vec![
            ("live".into(), answer(json!(1))),
            ("c1".into(), answer(json!(2))),
        ];
        let outcome = answer_of(expired, cancel.token(), Duration::ZERO, call()).await;
        assert_eq!(outcome.output["error"]["code"], TIMEOUT_CODE);
        assert_eq!(p.answer_batch(batch), Err(vec!["c1".to_string()]));
        p.answer("live", answer(json!("retry"))).unwrap();
        assert_eq!(live.rx.try_recv().unwrap().output, json!("retry"));
    }

    #[tokio::test]
    async fn an_answer_that_races_the_timeout_is_used_or_refused() {
        // It lands after the wait picked the timeout: still in time to be the result.
        let (taken, o) = race(false, Gap::Decided).await;
        assert_eq!(taken, Ok(()));
        assert_kept_or_refused(taken, &o, TIMEOUT_CODE);
        // It lands once the timeout is final: refused, so the caller gets an error.
        let (taken, o) = race(false, Gap::Settled).await;
        assert_eq!(taken, Err(NotWaiting));
        assert_kept_or_refused(taken, &o, TIMEOUT_CODE);
    }

    #[tokio::test]
    async fn an_answer_that_races_a_cancel_is_used_or_refused() {
        let (taken, o) = race(true, Gap::Decided).await;
        assert_eq!(taken, Ok(()));
        assert_kept_or_refused(taken, &o, "interrupted");
        let (taken, o) = race(true, Gap::Settled).await;
        assert_eq!(taken, Err(NotWaiting));
        assert_kept_or_refused(taken, &o, "interrupted");
    }

    #[tokio::test]
    async fn an_answer_in_before_the_cancel_is_seen_is_the_result() {
        let p = Arc::new(PendingCallerCalls::default());
        let w = p.wait("c1").unwrap();
        let cancel = super::super::exec::CancelSource::new();
        // The answer lands and the turn is cancelled before the call's task runs again: the
        // (biased) wait sees both and picks the cancel.
        assert_eq!(p.answer("c1", answer(json!("raced"))), Ok(()));
        cancel.cancel();
        let o = answer_of(w, cancel.token(), Duration::from_secs(300), call()).await;
        assert_kept_or_refused(Ok(()), &o, "interrupted");
        assert_eq!(p.len(), 0);
    }
}
