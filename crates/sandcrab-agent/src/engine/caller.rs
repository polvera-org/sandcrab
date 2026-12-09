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

    #[cfg(test)]
    fn len(&self) -> usize {
        self.calls.lock().expect("lock").len()
    }
}

/// One call waiting for its answer. Dropping it takes the call out of the pending ones.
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
    }
}

pub(crate) const TIMEOUT_CODE: &str = "caller_tool_timeout";

const CANCELLED: &str = "the user interrupted the turn while this tool call waited for its \
    answer; no answer was taken (whether the caller ran it is not known)";

/// The result of a caller tool call: its answer, or an error when none came within
/// `timeout` or the turn was cancelled first.
pub(crate) async fn answer_of(
    mut waiting: Waiting,
    cancel: CancelToken,
    timeout: Duration,
    (id, name, input): (&str, &str, Value),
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
}
