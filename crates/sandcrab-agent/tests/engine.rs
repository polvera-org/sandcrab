//! The session engine driven through its public interface (operations in, events out) with
//! a scripted fake model and a fake tool executor: no network, no sandbox.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sandcrab_agent::cost::UsageTotals;
use sandcrab_agent::engine::exec::fake::FakeExecutor;
use sandcrab_agent::engine::history::count_images;
use sandcrab_agent::engine::{
    self, EngineConfig, EngineHandle, Event, EventKind, Events, InFlight, Notice, Op,
    SessionStorage, Steered, ToolTiming, TurnOutcome, TurnTimings,
};
use sandcrab_agent::llm::fake::{ScriptedLlm, bad_request, reply, text, tool_use};
use sandcrab_agent::llm::{EventSink, LlmClient, LlmEvent, LlmStream, Request, Response};
use sandcrab_agent::ports::store::FileSessionStore;
use sandcrab_agent::store::{Record, SessionHeader, SessionSpec, StepRecord, now_ts};
use serde_json::{Value, json};

const DEADLINE: Duration = Duration::from_secs(20);

struct Rig {
    engine: EngineHandle,
    events: Events,
    /// Every event received so far.
    seen: Vec<Event>,
}

/// What a finished turn reported.
struct Finished {
    outcome: TurnOutcome,
    timings: TurnTimings,
    in_flight: Option<InFlight>,
}

fn rig_with(cfg: EngineConfig) -> Rig {
    let (engine, events) = engine::start(cfg);
    Rig {
        engine,
        events,
        seen: Vec::new(),
    }
}

fn rig(llm: Arc<dyn LlmClient>, exec: Arc<FakeExecutor>) -> Rig {
    rig_with(EngineConfig::new(llm, exec, "sys", Vec::new()))
}

impl Rig {
    async fn next(&mut self) -> Event {
        let ev = tokio::time::timeout(DEADLINE, self.events.recv())
            .await
            .expect("an event before the deadline")
            .expect("the event stream is open");
        self.seen.push(ev.clone());
        ev
    }

    /// Read events until `stop` matches one; returns it.
    async fn until(&mut self, stop: impl Fn(&EventKind) -> bool) -> Event {
        loop {
            let ev = self.next().await;
            if stop(&ev.kind) {
                return ev;
            }
        }
    }

    async fn finish(&mut self) -> Finished {
        let ev = self
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await;
        match ev.kind {
            EventKind::TurnFinished {
                outcome,
                timings,
                in_flight,
                ..
            } => Finished {
                outcome,
                timings,
                in_flight,
            },
            _ => unreachable!(),
        }
    }

    async fn turn(&mut self, prompt: &str) -> Finished {
        self.engine.prompt(prompt).unwrap();
        self.finish().await
    }

    async fn history(&self) -> Vec<Value> {
        tokio::time::timeout(DEADLINE, self.engine.history())
            .await
            .expect("history before the deadline")
            .unwrap()
    }

    /// Close the session and read the stream to its end.
    async fn close(mut self) -> Vec<Event> {
        self.engine.close().unwrap();
        self.until(|k| matches!(k, EventKind::Closed { .. })).await;
        assert!(
            tokio::time::timeout(DEADLINE, self.events.recv())
                .await
                .unwrap()
                .is_none(),
            "nothing after Closed"
        );
        self.seen
    }

    /// Short names of the events seen, for order assertions.
    fn names(&self) -> Vec<String> {
        self.seen.iter().map(|e| name(&e.kind)).collect()
    }
}

fn name(k: &EventKind) -> String {
    match k {
        EventKind::Ready { .. } => "ready".into(),
        EventKind::SandboxReady { .. } => "sandbox_ready".into(),
        EventKind::SandboxFailed { .. } => "sandbox_failed".into(),
        EventKind::SandboxStopped { .. } => "sandbox_stopped".into(),
        EventKind::TurnStarted { turn } => format!("turn_started:{turn}"),
        EventKind::BlockStarted { kind } => format!("block_started:{kind}"),
        EventKind::TextDelta { text } => format!("text:{text}"),
        EventKind::ThinkingDelta { text } => format!("thinking:{text}"),
        EventKind::BlockFinished { kind } => format!("block_finished:{kind}"),
        EventKind::Retry { attempt, .. } => format!("retry:{attempt}"),
        EventKind::Usage { step, .. } => format!("usage:{step}"),
        EventKind::ToolCallStarted { id, .. } => format!("tool_started:{id}"),
        EventKind::ToolCallWaiting { id, .. } => format!("tool_waiting:{id}"),
        EventKind::ToolCallFinished { outcome, .. } => format!("tool_finished:{}", outcome.id),
        EventKind::Notice(n) => format!("notice:{n:?}"),
        EventKind::Error { .. } => "error".into(),
        EventKind::TurnFinished { turn, .. } => format!("turn_finished:{turn}"),
        EventKind::HistoryReset => "history_reset".into(),
        EventKind::Compacted { reason, .. } => format!("compacted:{}", reason.as_str()),
        EventKind::Closed { .. } => "closed".into(),
    }
}

fn result_json(block: &Value) -> Value {
    serde_json::from_str(block["content"].as_str().unwrap()).unwrap()
}

fn thinking(t: &str) -> Value {
    json!({"type": "thinking", "thinking": t, "signature": "c2ln"})
}

#[tokio::test]
async fn a_turn_is_an_ordered_stream_of_events() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                thinking("Listing first."),
                text("Looking around."),
                tool_use("t1", "bash", json!({"command": "ls"})),
                tool_use("t2", "bash", json!({"command": "pwd"})),
            ],
            "tool_use",
        ),
        reply(vec![text("Done.")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let mut r = rig(llm.clone(), exec.clone());
    let done = r.turn("look around").await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    assert_eq!(done.in_flight, None);

    // Sequence numbers start at 1, have no gaps, and every event names the session.
    for (i, ev) in r.seen.iter().enumerate() {
        assert_eq!(ev.seq, i as u64 + 1);
        assert_eq!(&*ev.session, r.engine.session());
    }
    let mut names = r.names();
    // The sandbox reports on its own schedule; the two results arrive as they finish.
    names.retain(|n| n != "sandbox_ready");
    let pos = |n: &str| {
        names
            .iter()
            .position(|x| x == n)
            .unwrap_or_else(|| panic!("{n}"))
    };
    assert_eq!(
        names[..12],
        [
            "ready",
            "turn_started:1",
            "block_started:thinking",
            "thinking:Listing first.",
            "block_finished:thinking",
            "block_started:text",
            "text:Looking around.",
            "block_finished:text",
            "block_started:tool_use",
            "block_finished:tool_use",
            "block_started:tool_use",
            "block_finished:tool_use",
        ]
    );
    assert_eq!(
        names[12..15],
        ["usage:1", "tool_started:t1", "tool_started:t2"]
    );
    assert!(pos("tool_finished:t1") > pos("tool_started:t2"));
    assert!(pos("tool_finished:t2") > pos("tool_started:t2"));
    assert_eq!(
        names[17..],
        [
            "block_started:text",
            "text:Done.",
            "block_finished:text",
            "usage:2",
            "turn_finished:1"
        ]
    );

    // What went to the model: results in one message, in call order; thinking echoed
    // verbatim (signature included).
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1][1]["content"][0], thinking("Listing first."));
    let results = reqs[1][2]["content"].as_array().unwrap();
    assert_eq!(results[0]["tool_use_id"], "t1");
    assert_eq!(results[1]["tool_use_id"], "t2");
    assert_eq!(result_json(&results[0])["stdout"], "ls");
    assert_eq!(result_json(&results[1])["stdout"], "pwd");
    assert_eq!(exec.calls().len(), 2);

    // The tool events carry the call and its timing.
    let started = r
        .seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCallStarted { id, name, input } if id == "t1" => {
                Some((name.clone(), input.clone()))
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(started, ("bash".to_owned(), json!({"command": "ls"})));
    let finished: Vec<ToolTiming> = r
        .seen
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, timing } => {
                assert!(!outcome.is_error);
                timing.clone()
            }
            _ => None,
        })
        .collect();
    assert_eq!(finished.len(), 2);
    let in_turn: Vec<&ToolTiming> = done.timings.tools().collect();
    assert_eq!(in_turn.len(), 2);
    assert_eq!(
        (in_turn[0].id.as_str(), in_turn[1].id.as_str()),
        ("t1", "t2")
    );
    for t in &finished {
        assert!(in_turn.contains(&t));
        assert!(t.block_stop_us.unwrap() <= t.start_us && t.start_us <= t.end_us);
    }

    assert_eq!(r.history().await, {
        let mut h = reqs[1].clone();
        h.push(json!({"role": "assistant", "content": [text("Done.")]}));
        h
    });
    let all = r.close().await;
    assert!(matches!(
        &all.last().unwrap().kind,
        EventKind::Closed { sandbox: Some(id), destroy_error: None } if id == "fake-sandbox"
    ));
    assert!(exec.is_closed());
}

#[tokio::test]
async fn the_first_request_does_not_wait_for_the_sandbox_but_the_first_tool_call_does() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::not_ready());
    let mut r = rig(llm.clone(), exec.clone());
    r.engine.prompt("go").unwrap();

    // The model answered while the "sandbox" is still starting.
    r.until(|k| matches!(k, EventKind::Usage { step: 1, .. }))
        .await;
    assert_eq!(llm.requests().len(), 1);
    assert!(!r.names().contains(&"sandbox_ready".to_owned()));

    // The tool call is held back: nothing was dispatched, no event arrives.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(exec.calls().is_empty());
    assert!(r.events.try_recv().is_err(), "{:?}", r.names());

    exec.set_ready(Ok(()));
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    assert_eq!(exec.calls().len(), 1);
    let names = r.names();
    let pos = |n: &str| names.iter().position(|x| x == n).unwrap();
    assert!(pos("usage:1") < pos("tool_started:t1"));
    assert!(pos("tool_started:t1") < pos("tool_finished:t1"));
    assert!(names.contains(&"sandbox_ready".to_owned()));

    // The wait is its own mark: it is neither tool time nor harness overhead.
    let step = &done.timings.steps[0];
    assert!(step.sandbox_wait_us >= 60_000, "{step:?}");
    assert!(step.tools_us() < step.sandbox_wait_us, "{step:?}");
    assert!(step.overhead_us() < 30_000, "{step:?}");
    assert_eq!(done.timings.steps[1].sandbox_wait_us / 1000, 0);
    r.close().await;
}

#[tokio::test]
async fn a_sandbox_that_never_comes_up_ends_the_turn_at_the_first_tool_call() {
    let llm = Arc::new(ScriptedLlm::new(vec![reply(
        vec![tool_use("t1", "bash", json!({"command": "ls"}))],
        "tool_use",
    )]));
    let exec = Arc::new(FakeExecutor::not_ready());
    exec.set_ready(Err("no such template".into()));
    let mut r = rig(llm, exec.clone());
    let done = r.turn("go").await;
    assert_eq!(
        done.outcome,
        TurnOutcome::SandboxLost("no such template".into())
    );
    assert!(exec.calls().is_empty());
    assert!(r.seen.iter().any(|e| matches!(
        &e.kind,
        EventKind::SandboxFailed { message } if message == "no such template"
    )));
    // The call is still answered, so the history stays sendable.
    let h = r.history().await;
    let res = &h.last().unwrap()["content"][0];
    assert_eq!(res["tool_use_id"], "t1");
    assert_eq!(result_json(res)["error"]["code"], "sandbox_unavailable");
    r.close().await;
}

/// A model that sends the start of a text block and then never finishes.
struct Stalls;

impl LlmClient for Stalls {
    fn model(&self) -> &str {
        "stalls"
    }
    fn send(&self, _req: &Request<'_>) -> LlmStream {
        LlmStream::spawn(|mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            tx.on_event(LlmEvent::FirstByte);
            tx.on_event(LlmEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            });
            tx.on_event(LlmEvent::TextDelta("I will".into()));
            std::future::pending::<Result<Response, _>>().await
        })
    }
}

#[tokio::test]
async fn cancel_during_the_model_request_stops_the_stream_and_reports_it() {
    let exec = Arc::new(FakeExecutor::new());
    let mut r = rig(Arc::new(Stalls), exec);
    r.engine.prompt("hi").unwrap();
    r.until(|k| matches!(k, EventKind::TextDelta { .. })).await;
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(done.in_flight, Some(InFlight::Model { step: 1, blocks: 1 }));
    // Nothing of the dropped response is kept.
    assert_eq!(
        r.history().await,
        [json!({"role": "user", "content": "hi"})]
    );
    // A cancel with no turn running is a no-op.
    r.engine.cancel().unwrap();
    assert_eq!(r.history().await.len(), 1);
    r.close().await;
}

#[tokio::test]
async fn cancel_during_tools_reports_the_running_calls_and_keeps_the_history_valid() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("slow", "bash", json!({"command": "sleep 600"})),
                tool_use("fast", "file_read", json!({"path": "a"})),
            ],
            "tool_use",
        ),
        reply(vec![text("stopped")], "end_turn"),
    ]));
    // A call that does not react to its cancel token: the engine waits, then drops it.
    let exec = Arc::new(FakeExecutor::new().slow("bash", Duration::from_secs(600)));
    let wait = Duration::from_millis(150);
    let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
    cfg.cancel_wait = wait;
    let mut r = rig_with(cfg);
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallFinished { outcome, .. } if outcome.id == "fast"))
        .await;
    let cancelled_at = Instant::now();
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert!(
        cancelled_at.elapsed() >= wait,
        "the call gets the whole wait"
    );
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(
        done.in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![("slow".into(), "bash".into())],
            unconfirmed: vec!["slow".into()],
        })
    );
    assert!(exec.stopped().is_empty());
    // Both calls are answered: the finished one with its result, the other as interrupted.
    let h = r.history().await;
    let results = h.last().unwrap()["content"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_use_id"], "slow");
    assert_eq!(results[0]["is_error"], true);
    let slow = result_json(&results[0]);
    assert_eq!(slow["error"]["code"], "interrupted");
    assert!(
        slow["error"]["message"]
            .as_str()
            .unwrap()
            .contains("abandoned"),
        "{slow}"
    );
    assert_eq!(results[1]["tool_use_id"], "fast");
    assert_eq!(result_json(&results[1])["error"]["code"], "unimplemented");
    // Only the call that ran has a timing.
    assert_eq!(done.timings.tools().count(), 1);

    // The session goes on.
    assert_eq!(r.turn("and now?").await.outcome, TurnOutcome::Done);
    assert_eq!(llm.requests()[1][..3], h[..]);
    r.close().await;
}

fn one_slow_bash() -> Arc<ScriptedLlm> {
    Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("slow", "bash", json!({"command": "sleep 600"}))],
            "tool_use",
        ),
        reply(vec![text("stopped")], "end_turn"),
    ]))
}

/// The cancel token reaches the running call; what it returns when it stops is its result.
#[tokio::test]
async fn cancel_stops_a_running_call_and_records_its_partial_result() {
    let llm = one_slow_bash();
    let exec = Arc::new(
        FakeExecutor::new()
            .slow("bash", Duration::from_secs(600))
            .stoppable("bash"),
    );
    // The wait is far longer than the test's deadline: only a stopped call ends the turn.
    let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
    cfg.cancel_wait = Duration::from_secs(3600);
    let mut r = rig_with(cfg);
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallStarted { .. }))
        .await;
    r.engine.cancel().unwrap();
    let finished = r
        .until(|k| matches!(k, EventKind::ToolCallFinished { .. }))
        .await;
    match finished.kind {
        EventKind::ToolCallFinished { outcome, timing } => {
            assert!(outcome.cancelled() && !outcome.is_error, "{outcome:?}");
            assert!(timing.is_some(), "a call that returned has its timing");
        }
        _ => unreachable!(),
    }
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(
        done.in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![("slow".into(), "bash".into())],
            unconfirmed: Vec::new(),
        })
    );
    assert_eq!(exec.stopped(), ["bash"]);
    let h = r.history().await;
    let results = h.last().unwrap()["content"].as_array().unwrap();
    let slow = result_json(&results[0]);
    assert_eq!(slow["cancelled"], true);
    assert_eq!(slow["stdout"], "partial");
    assert!(results[0].get("is_error").is_none());

    // The history is valid: the session goes on from it.
    assert_eq!(r.turn("and now?").await.outcome, TurnOutcome::Done);
    assert_eq!(llm.requests()[1][..3], h[..]);
    r.close().await;
}

/// The wait for a call that does not stop ends at a second cancel, and at a close.
#[tokio::test]
async fn a_second_cancel_or_a_close_ends_the_wait() {
    let stuck = || {
        let exec = Arc::new(FakeExecutor::new().slow("bash", Duration::from_secs(600)));
        let mut cfg = EngineConfig::new(one_slow_bash(), exec.clone(), "sys", Vec::new());
        cfg.cancel_wait = Duration::from_secs(3600);
        (rig_with(cfg), exec)
    };

    let (mut r, _exec) = stuck();
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallStarted { .. }))
        .await;
    r.engine.cancel().unwrap();
    // The engine is waiting for the call: nothing more arrives.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), r.events.recv())
            .await
            .is_err()
    );
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert!(
        matches!(&done.in_flight, Some(InFlight::Tools { unconfirmed, .. }) if unconfirmed == &["slow"]),
        "{:?}",
        done.in_flight
    );
    // More cancels change nothing.
    r.engine.cancel().unwrap();
    r.close().await;

    let (mut r, exec) = stuck();
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallStarted { .. }))
        .await;
    r.engine.cancel().unwrap();
    let all = r.close().await;
    let names: Vec<String> = all.iter().map(|e| name(&e.kind)).collect();
    assert_eq!(names[names.len() - 2..], ["turn_finished:1", "closed"]);
    assert!(exec.is_closed());

    // A close with no cancel before it does not wait either.
    let (mut r, exec) = stuck();
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallStarted { .. }))
        .await;
    r.close().await;
    assert!(exec.is_closed());
}

/// A cancel while the sandbox is still starting: no call was dispatched, the turn ends at
/// once, and closing the session still tears the executor down.
#[tokio::test]
async fn cancel_while_the_sandbox_starts_runs_nothing_and_close_tears_it_down() {
    let exec = Arc::new(FakeExecutor::not_ready());
    let mut cfg = EngineConfig::new(one_slow_bash(), exec.clone(), "sys", Vec::new());
    cfg.cancel_wait = Duration::from_secs(3600);
    let mut r = rig_with(cfg);
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::Usage { .. })).await;
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(
        done.in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![("slow".into(), "bash".into())],
            unconfirmed: Vec::new(),
        })
    );
    assert!(exec.calls().is_empty());
    let h = r.history().await;
    let res = result_json(&h.last().unwrap()["content"][0]);
    assert_eq!(res["error"]["code"], "interrupted");
    assert!(
        res["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not run"),
        "{res}"
    );
    // The "spawn" finishes after the cancel: the sandbox is the session's, and closing it
    // destroys it.
    exec.set_ready(Ok(()));
    r.close().await;
    assert!(exec.is_closed());
}

#[tokio::test]
async fn operations_that_cannot_run_are_answered_with_an_error() {
    let exec = Arc::new(FakeExecutor::new());
    let mut r = rig(Arc::new(Stalls), exec);
    let error = |ev: Event| match ev.kind {
        EventKind::Error { message } => message,
        other => panic!("{other:?}"),
    };

    // Compacting an empty conversation changes nothing and says so.
    r.engine.send(Op::Compact).unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.starts_with("nothing to compact"), "{e}");

    r.engine.continue_turn().unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("history must end in a user message"), "{e}");

    // One turn at a time.
    r.engine.prompt("first").unwrap();
    r.until(|k| matches!(k, EventKind::TextDelta { .. })).await;
    r.engine.prompt("second").unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("`prompt` rejected: a turn is running"), "{e}");
    r.engine.continue_turn().unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("`continue` rejected: a turn is running"), "{e}");
    r.engine.reset().unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("`reset` rejected"), "{e}");
    r.engine.compact().unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("`compact` rejected"), "{e}");

    // A history request made during a turn is answered when the turn is over.
    let engine = r.engine.clone();
    let history = tokio::spawn(async move { engine.history().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!history.is_finished());
    r.engine.cancel().unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Interrupted);
    assert_eq!(history.await.unwrap().unwrap().len(), 1);

    r.engine.reset().unwrap();
    r.until(|k| matches!(k, EventKind::HistoryReset)).await;
    assert!(r.history().await.is_empty());
    r.close().await;
}

#[tokio::test]
async fn close_cancels_the_running_turn_and_dropping_every_handle_closes() {
    let exec = Arc::new(FakeExecutor::new());
    let mut r = rig(Arc::new(Stalls), exec.clone());
    r.engine.prompt("hi").unwrap();
    r.until(|k| matches!(k, EventKind::TextDelta { .. })).await;
    let all = r.close().await;
    let names: Vec<String> = all.iter().map(|e| name(&e.kind)).collect();
    assert_eq!(names[names.len() - 2..], ["turn_finished:1", "closed"]);
    assert!(exec.is_closed());

    // No handle left: the session ends by itself and the executor is torn down.
    let exec = Arc::new(FakeExecutor::new());
    let Rig {
        engine, mut events, ..
    } = rig(Arc::new(ScriptedLlm::new(Vec::new())), exec.clone());
    drop(engine);
    let mut last = None;
    while let Some(ev) = tokio::time::timeout(DEADLINE, events.recv()).await.unwrap() {
        last = Some(ev.kind);
    }
    assert!(matches!(last, Some(EventKind::Closed { .. })), "{last:?}");
    assert!(exec.is_closed());
}

/// Fails the first attempt after some output, then answers.
struct RetriesOnce;

impl LlmClient for RetriesOnce {
    fn model(&self) -> &str {
        "retries"
    }
    fn send(&self, _req: &Request<'_>) -> LlmStream {
        LlmStream::spawn(|mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            tx.on_event(LlmEvent::FirstByte);
            tx.on_event(LlmEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            });
            tx.on_event(LlmEvent::TextDelta("half an ans".into()));
            tx.on_event(LlmEvent::Retry {
                attempt: 1,
                wait: Duration::from_millis(5),
                reason: "overloaded".into(),
            });
            tokio::time::sleep(Duration::from_millis(5)).await;
            tx.on_event(LlmEvent::RequestSent);
            tx.on_event(LlmEvent::FirstByte);
            let resp = reply(vec![text("a whole answer")], "end_turn");
            tx.on_event(LlmEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            });
            tx.on_event(LlmEvent::TextDelta("a whole answer".into()));
            tx.on_event(LlmEvent::BlockStop {
                index: 0,
                block: resp.content[0].clone(),
                invalid_input: None,
            });
            Ok(resp)
        })
    }
}

#[tokio::test]
async fn a_retried_request_keeps_only_the_final_answer() {
    let mut r = rig(Arc::new(RetriesOnce), Arc::new(FakeExecutor::new()));
    let done = r.turn("q").await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    let names = r.names();
    let retry = names.iter().position(|n| n == "retry:1").unwrap();
    assert!(names[..retry].contains(&"text:half an ans".to_owned()));
    assert!(names[retry..].contains(&"text:a whole answer".to_owned()));
    let h = r.history().await;
    assert_eq!(h[1]["content"], json!([text("a whole answer")]));
    let step = &done.timings.steps[0];
    assert_eq!(step.retries, 1);
    // Model time runs from the first attempt; first-byte marks are those of the last one.
    assert!(step.model_us() >= 5_000, "{step:?}");
    assert!(step.first_byte_us.unwrap() >= step.request_sent_us.unwrap() + 5_000);
    r.close().await;
}

#[tokio::test]
async fn timings_split_a_step_into_model_tools_and_harness() {
    let llm = Arc::new(
        ScriptedLlm::new(vec![
            reply(
                vec![
                    tool_use("t1", "bash", json!({"command": "a"})),
                    tool_use("t2", "bash", json!({"command": "b"})),
                ],
                "tool_use",
            ),
            reply(vec![text("ok")], "end_turn"),
        ])
        .with_delay(Duration::from_millis(40)),
    );
    let exec = Arc::new(FakeExecutor::new().slow("bash", Duration::from_millis(25)));
    let mut r = rig(llm, exec);
    let done = r.turn("go").await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    let t = &done.timings;
    assert_eq!(t.steps.len(), 2);
    let s = &t.steps[0];
    assert_eq!(s.step, 1);
    // Marks are in order.
    let sent = s.request_sent_us.unwrap();
    let byte = s.first_byte_us.unwrap();
    let token = s.first_token_us.unwrap();
    let stop = s.message_stop_us.unwrap();
    assert!(s.start_us <= sent && sent <= byte && byte <= token && token <= stop);
    assert!(stop <= s.tools[0].start_us && s.tools[0].end_us <= s.end_us);
    // The model's 40 ms and the tools' 25 ms (two calls side by side, not 50 ms) are theirs.
    assert!(s.model_us() >= 40_000, "{s:?}");
    for c in &s.tools {
        assert!(c.round_trip_us() >= 25_000, "{c:?}");
    }
    assert!(s.tools_us() >= 25_000, "{s:?}");
    assert!(
        s.tools_us() < s.tools[0].round_trip_us() + s.tools[1].round_trip_us(),
        "{s:?}"
    );
    assert_eq!(
        s.wall_us(),
        s.model_us() + s.tools_us() + s.sandbox_wait_us + s.overhead_us()
    );
    // Time to first token: the model's share is the delay, ours is what is left.
    assert!(t.first_token_us().unwrap() >= 40_000);
    assert!(t.model_first_token_us().unwrap() >= 40_000);
    assert_eq!(
        t.first_token_us().unwrap(),
        t.harness_first_token_us().unwrap() + t.model_first_token_us().unwrap()
    );
    assert!(t.total_us >= t.steps[1].end_us);
    assert_eq!(t.overhead_us(), s.overhead_us() + t.steps[1].overhead_us());
    r.close().await;
}

fn percentile(sorted: &[u64], p: usize) -> u64 {
    sorted[(sorted.len() * p / 100).min(sorted.len() - 1)]
}

/// Sorted samples of one fake-driven run: harness overhead per step, harness time to first
/// token and tool round trips, in microseconds, and how many messages the history reached.
struct Overhead {
    step: Vec<u64>,
    first_token: Vec<u64>,
    round_trip: Vec<u64>,
    messages: usize,
}

impl Overhead {
    fn print(&self, what: &str) {
        let line = |what: &str, v: &[u64]| {
            println!(
                "  {what}: p50 {} us, p95 {} us, max {} us (n = {})",
                percentile(v, 50),
                percentile(v, 95),
                v[v.len() - 1],
                v.len()
            );
        };
        println!(
            "{what}: fake model, fake executor; history grows to {} messages",
            self.messages
        );
        line("harness overhead per step", &self.step);
        line("harness time to first token", &self.first_token);
        line("tool round trip (fake executor)", &self.round_trip);
    }
}

/// 20 turns of 10 tool rounds (two calls each) and a final answer, with the journal given.
async fn measure_overhead(store: Option<SessionStorage>) -> Overhead {
    const TURNS: usize = 20;
    const STEPS: usize = 10;
    let mut script = Vec::new();
    for turn in 0..TURNS {
        for step in 0..STEPS {
            let id = |n: u8| format!("t{turn}_{step}_{n}");
            script.push(reply(
                vec![
                    text("working"),
                    tool_use(&id(1), "bash", json!({"command": format!("echo {step}")})),
                    tool_use(&id(2), "bash", json!({"command": "ls -la"})),
                ],
                "tool_use",
            ));
        }
        script.push(reply(vec![text("done")], "end_turn"));
    }
    let llm = Arc::new(ScriptedLlm::new(script));
    let mut cfg = EngineConfig::new(
        llm.clone(),
        Arc::new(FakeExecutor::new()),
        "sys",
        Vec::new(),
    );
    cfg.store = store;
    let mut r = rig_with(cfg);
    let mut o = Overhead {
        step: Vec::new(),
        first_token: Vec::new(),
        round_trip: Vec::new(),
        messages: 0,
    };
    for turn in 0..TURNS {
        let done = r.turn(&format!("task {turn}")).await;
        assert_eq!(done.outcome, TurnOutcome::Done);
        assert_eq!(done.timings.steps.len(), STEPS + 1);
        o.first_token
            .push(done.timings.harness_first_token_us().unwrap());
        o.step
            .extend(done.timings.steps.iter().map(|s| s.overhead_us()));
        o.round_trip
            .extend(done.timings.tools().map(ToolTiming::round_trip_us));
    }
    o.messages = llm.requests().last().unwrap().len();
    r.close().await;
    for v in [&mut o.step, &mut o.first_token, &mut o.round_trip] {
        v.sort_unstable();
    }
    o
}

/// The harness numbers a fake-driven run can show: the model and the tools answer at once,
/// so what the marks report is the engine's own work (history bookkeeping, events, joining
/// tool tasks). Run with `--nocapture` to see them. The asserted bounds are the budgets of
/// the design (10 ms per step, 5 ms to first token), far above what is measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_overhead_stays_inside_the_budget() {
    let o = measure_overhead(None).await;
    o.print("no journal");
    assert!(percentile(&o.step, 50) < 10_000, "{:?}", o.step);
    assert!(
        percentile(&o.first_token, 50) < 5_000,
        "{:?}",
        o.first_token
    );
}

/// M2: the journal is written at every step (two records per tool round), and that must
/// not slow the loop down: a step record is one `write` of what changed, its `fdatasync`
/// runs off the engine's task. Budget: 1 ms added per step (two records at most), asserted
/// on the write itself; the two whole runs are printed for comparison only (they differ by
/// more than the journal costs from one run to the next). Run with `--nocapture` to see the numbers next to a run without one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_journaling_stays_inside_the_per_step_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.jsonl");
    let header = SessionHeader::new("bench", "fake-model", "sys", SessionSpec::default());
    let plain = measure_overhead(None).await;
    let store = Arc::new(FileSessionStore::new(dir.path().to_path_buf()));
    let journaled = measure_overhead(Some(SessionStorage::create(store, header).unwrap())).await;
    plain.print("no journal");
    journaled.print("step journal");
    let records = std::fs::read_to_string(&path).unwrap().lines().count();
    println!(
        "journal: {records} records, {} bytes",
        std::fs::metadata(&path).unwrap().len()
    );
    // Header, 20 turns of (10 rounds x 2 step records + the last answer's + the turn's), end.
    assert_eq!(records, 1 + 20 * (10 * 2 + 2) + 1);
    // The write itself, measured alone: a step record with a 4 KiB tool result, appended
    // to a journal that the background flush is working on.
    let mut w = SessionStorage::create(
        Arc::new(FileSessionStore::new(dir.path().to_path_buf())),
        SessionHeader::new("append", "fake-model", "sys", SessionSpec::default()),
    )
    .unwrap();
    let mut sync = sandcrab_agent::store::BackgroundSync::start();
    let message = json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "t1", "content": "x".repeat(4096)},
    ]});
    let mut appends = Vec::new();
    for n in 0..500u32 {
        let record = Record::Step(StepRecord {
            ts: now_ts(),
            turn: 1,
            step: n,
            model: "fake-model".into(),
            base: n as usize,
            messages: std::borrow::Cow::Borrowed(std::slice::from_ref(&message)),
            totals: UsageTotals::default(),
            compaction: None,
            provider: None,
        });
        let at = Instant::now();
        w.journal_mut().append_unsynced(&record).unwrap();
        if let Some(target) = w.journal_mut().sync_target() {
            sync.request(target);
        }
        appends.push(at.elapsed().as_micros() as u64);
        if n % 50 == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    sync.stop().await;
    appends.sort_unstable();
    println!(
        "one step record (4 KiB), write + flush request: p50 {} us, p95 {} us, max {} us (n = {})",
        percentile(&appends, 50),
        percentile(&appends, 95),
        appends[appends.len() - 1],
        appends.len()
    );
    // The budget: 1 ms per step. A step writes at most two records. Wall-clock limits fail on
    // shared CI runners and busy hosts for reasons that are not the journal (a hosted macOS
    // runner measured p95 613 us), so the limit is asserted only on request, on an idle host:
    // SANDCRAB_TIMING_ASSERT=1 cargo test -p sandcrab-agent --test engine step_journaling
    if std::env::var_os("SANDCRAB_TIMING_ASSERT").is_some() {
        assert!(percentile(&appends, 95) < 500, "{appends:?}");
    }
}

#[tokio::test]
async fn refusals_cut_off_responses_and_bad_tool_input_are_noticed() {
    let mut bad_json = reply(vec![tool_use("t1", "bash", json!({}))], "tool_use");
    bad_json
        .invalid_tool_inputs
        .insert("t1".into(), "{\"command\": \"ls".into());
    let mut refusal = reply(
        vec![tool_use("t4", "bash", json!({"command": "x"}))],
        "refusal",
    );
    refusal.stop_details = Some(json!({"type": "refusal", "category": "cyber"}));
    let llm = Arc::new(ScriptedLlm::new(vec![
        bad_json,
        reply(
            vec![tool_use("t2", "bash", json!({"command": "cat > big"}))],
            "max_tokens",
        ),
        reply(vec![text("partial")], "max_tokens"),
        refusal,
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let mut r = rig(llm, exec.clone());
    let done = r.turn("go").await;
    assert_eq!(done.outcome, TurnOutcome::Refused);
    assert!(exec.calls().is_empty(), "none of these calls may run");
    let notices: Vec<&Notice> = r
        .seen
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Notice(n) => Some(n),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        [
            &Notice::MaxTokensToolTruncated,
            &Notice::MaxTokensContinue,
            &Notice::Refused {
                category: "cyber".into()
            }
        ]
    );
    // Every call got a result event, none with a timing (none was dispatched).
    let finished: Vec<(String, String)> = r
        .seen
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, timing } => {
                assert!(timing.is_none() && outcome.is_error);
                Some((
                    outcome.id.clone(),
                    outcome.output["error"]["code"].as_str().unwrap().to_owned(),
                ))
            }
            _ => None,
        })
        .collect();
    let want = [
        ("t1", "INVALID_JSON"),
        ("t2", "max_tokens"),
        ("t4", "refused"),
    ];
    assert_eq!(finished.len(), want.len());
    for ((id, code), (wid, wcode)) in finished.iter().zip(want) {
        assert_eq!((id.as_str(), code.as_str()), (wid, wcode));
    }
    assert!(!r.names().iter().any(|n| n.starts_with("tool_started")));
    r.close().await;
}

fn image_result(id: &str, path: &str) -> Value {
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

/// user prompt, then `n` rounds of (assistant with thinking, image tool_result).
fn history_with_images(n: usize) -> Vec<Value> {
    let mut m = vec![json!({"role": "user", "content": "go"})];
    for i in 0..n {
        m.push(json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "tool_use", "id": format!("t{i}"), "name": "download", "input": {}},
        ]}));
        m.push(image_result(&format!("t{i}"), &format!("shot{i}.png")));
    }
    m
}

fn resumed(llm: Arc<ScriptedLlm>, history: Vec<Value>) -> Rig {
    let mut cfg = EngineConfig::new(llm, Arc::new(FakeExecutor::new()), "sys", Vec::new());
    cfg.history = history;
    rig_with(cfg)
}

/// A session can start from a history (what resume needs): it is the prefix of the first
/// request, untouched.
#[tokio::test]
async fn a_session_continues_from_a_given_history() {
    let llm = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let before = history_with_images(2);
    let mut r = resumed(llm.clone(), before.clone());
    assert_eq!(r.history().await, before);
    assert_eq!(r.turn("again").await.outcome, TurnOutcome::Done);
    let req = &llm.requests()[0];
    assert_eq!(req[..before.len()], before[..]);
    assert_eq!(req[before.len()]["content"], "again");
    r.close().await;
}

#[tokio::test]
async fn image_rejection_strips_the_images_and_retries_once() {
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Err(bad_request(
            "messages.2.content.0.content.1.image.source.base64: image dimensions exceed max allowed size for many-image requests: 2000 pixels",
        )),
        Ok(reply(vec![text("ok")], "end_turn")),
    ]));
    let mut history = history_with_images(1);
    history.push(json!({"role": "assistant", "content": [
        {"type": "thinking", "thinking": "", "signature": "late"},
        {"type": "text", "text": "looked"},
    ]}));
    let mut r = resumed(llm.clone(), history);
    assert_eq!(r.turn("again").await.outcome, TurnOutcome::Done);
    assert!(r.names().contains(&"notice:ImageRejected".to_owned()));
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 2, "exactly one retry");
    assert_eq!(count_images(&reqs[0]), 1);
    assert_eq!(count_images(&reqs[1]), 0);
    let note = reqs[1][2]["content"][0]["content"][1]["text"]
        .as_str()
        .unwrap();
    assert!(
        note.starts_with("[image removed: the API rejected it"),
        "{note}"
    );
    assert!(note.contains("shot0.png 1280x800"), "{note}");
    // thinking after the edit is gone, thinking before it stays
    assert_eq!(reqs[1][1]["content"][0]["type"], "thinking");
    assert_eq!(reqs[1][3]["content"][0]["type"], "text");
    assert_eq!(r.history().await.len(), 6);
    r.close().await;

    // A second image rejection on the retry is not retried again: the turn fails and is
    // rolled back, and no image is left to fail the next turn.
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Err(bad_request("Could not process image")),
        Err(bad_request("Could not process image")),
    ]));
    let history = history_with_images(2);
    let n = history.len();
    let mut r = resumed(llm.clone(), history);
    let done = r.turn("again").await;
    assert!(
        matches!(done.outcome, TurnOutcome::Failed(_)),
        "{:?}",
        done.outcome
    );
    assert_eq!(llm.requests().len(), 2);
    let names = r.names();
    let error = names.iter().position(|n| n == "error").unwrap();
    assert_eq!(names[error + 1], "notice:RolledBack");
    let h = r.history().await;
    assert_eq!(h.len(), n, "turn rolled back");
    assert_eq!(count_images(&h), 0);
    r.close().await;
}

// ---- Stored, replayable events: the wire shape and many readers (#70) ----

/// Every event kind, once. The `match` has no wildcard: a new kind does not compile here
/// until it is added to the list.
fn every_kind() -> Vec<EventKind> {
    use sandcrab_agent::engine::{CompactReason, ContextUsage, ExecutorInfo};
    use sandcrab_agent::llm::{ErrorClass, Usage};
    use sandcrab_agent::media::ImageAttachment;
    use sandcrab_agent::tools::ToolOutcome;
    let kinds = vec![
        EventKind::Ready {
            startup: Some(Duration::from_micros(1500)),
        },
        EventKind::Ready { startup: None },
        EventKind::SandboxReady {
            info: ExecutorInfo {
                id: "sb-1".into(),
                template: "base".into(),
                backend: "fake".into(),
                cwd: "/work".into(),
                ports: vec![(8080, "127.0.0.1:41000".into())],
                spawn: Duration::from_micros(250_000),
            },
        },
        EventKind::SandboxFailed {
            message: "no".into(),
        },
        EventKind::TurnStarted { turn: 1 },
        EventKind::BlockStarted {
            kind: "text".into(),
        },
        EventKind::TextDelta { text: "hi".into() },
        EventKind::ThinkingDelta { text: "hm".into() },
        EventKind::BlockFinished {
            kind: "text".into(),
        },
        EventKind::Retry {
            attempt: 2,
            wait: Duration::from_millis(1500),
            reason: "overloaded".into(),
        },
        EventKind::Usage {
            step: 1,
            model: "fake-model".into(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 3,
                ..Usage::default()
            },
            context: ContextUsage {
                used: 13,
                window: 200_000,
            },
        },
        EventKind::Compacted {
            reason: CompactReason::Overflow,
            method: engine::CompactMethod::Dropped,
            messages_before: 9,
            messages_after: 3,
            tokens_before: 900,
            tokens_after: 300,
            window: 1000,
        },
        EventKind::ToolCallStarted {
            id: "t1".into(),
            name: "download".into(),
            input: json!({"path": "a.png"}),
        },
        EventKind::ToolCallFinished {
            outcome: Arc::new(ToolOutcome {
                id: "t1".into(),
                name: "download".into(),
                input: json!({"path": "a.png"}),
                output: json!({"path": "a.png", "image": {"mime": "image/png", "width": 1, "height": 1}}),
                is_error: false,
                fatal: false,
                elapsed: Duration::from_micros(4200),
                image: Some(ImageAttachment {
                    media_type: "image/png",
                    data: "iVBORw0KGgoAAAANSUhEUg==".into(),
                    bytes: 16,
                    width: 1,
                    height: 1,
                }),
            }),
            timing: Some(ToolTiming {
                id: "t1".into(),
                name: "download".into(),
                block_stop_us: Some(10),
                start_us: 12,
                end_us: 4212,
            }),
        },
        EventKind::Notice(Notice::MaxTokensContinue),
        EventKind::Notice(Notice::MaxTokensToolTruncated),
        EventKind::Notice(Notice::ImageRejected),
        EventKind::Notice(Notice::RolledBack),
        EventKind::Notice(Notice::ImagesElided),
        EventKind::Notice(Notice::Refused {
            category: "cyber".into(),
        }),
        EventKind::Notice(Notice::MaxTurns { max: 5 }),
        EventKind::Error {
            message: "boom".into(),
        },
        EventKind::TurnFinished {
            turn: 1,
            outcome: TurnOutcome::Failed("x".into()),
            usage: Usage::default(),
            timings: TurnTimings::default(),
            in_flight: Some(InFlight::Model { step: 1, blocks: 2 }),
            failure: Some(ErrorClass::RateLimited),
        },
        EventKind::HistoryReset,
        EventKind::Closed {
            sandbox: Some("sb-1".into()),
            destroy_error: None,
        },
        EventKind::ToolCallWaiting {
            id: "c1".into(),
            name: "lookup".into(),
            input: json!({"q": "x"}),
        },
        EventKind::SandboxStopped {
            id: "sb-1".into(),
            reason: sandcrab_agent::engine::SandboxStopReason::Idle,
        },
    ];
    for k in &kinds {
        match k {
            EventKind::Ready { .. }
            | EventKind::SandboxReady { .. }
            | EventKind::SandboxFailed { .. }
            | EventKind::SandboxStopped { .. }
            | EventKind::TurnStarted { .. }
            | EventKind::BlockStarted { .. }
            | EventKind::TextDelta { .. }
            | EventKind::ThinkingDelta { .. }
            | EventKind::BlockFinished { .. }
            | EventKind::Retry { .. }
            | EventKind::Usage { .. }
            | EventKind::Compacted { .. }
            | EventKind::ToolCallStarted { .. }
            | EventKind::ToolCallWaiting { .. }
            | EventKind::ToolCallFinished { .. }
            | EventKind::Notice(_)
            | EventKind::Error { .. }
            | EventKind::TurnFinished { .. }
            | EventKind::HistoryReset
            | EventKind::Closed { .. } => {}
        }
    }
    kinds
}

#[test]
fn every_event_round_trips_through_json_in_a_flat_stable_shape() {
    for (i, kind) in every_kind().into_iter().enumerate() {
        let ev = Event {
            session: Arc::from("s1"),
            seq: i as u64 + 1,
            at: Duration::from_micros(77),
            kind,
        };
        let wire = serde_json::to_value(&ev).unwrap();
        let back: Event =
            serde_json::from_value(wire.clone()).unwrap_or_else(|e| panic!("{wire}: {e}"));
        assert_eq!(serde_json::to_value(&back).unwrap(), wire);
        assert_eq!((back.seq, back.at), (ev.seq, ev.at));
        assert_eq!(&*back.session, "s1");
        assert_eq!(name(&back.kind), name(&ev.kind));
        assert_eq!(
            (&wire["session"], &wire["seq"]),
            (&json!("s1"), &json!(i + 1))
        );
        assert_eq!(wire["at_us"], 77);
        assert!(wire["type"].is_string(), "{wire}");
    }
    let wire = |k: EventKind| {
        serde_json::to_value(Event {
            session: Arc::from("s1"),
            seq: 1,
            at: Duration::ZERO,
            kind: k,
        })
        .unwrap()
    };
    let kinds = every_kind();
    assert_eq!(
        wire(kinds[0].clone()),
        json!({"session": "s1", "seq": 1, "at_us": 0, "type": "ready", "startup_us": 1500})
    );
    assert_eq!(wire(kinds[2].clone())["info"]["spawn_us"], 250_000);
    assert_eq!(wire(kinds[9].clone())["wait_us"], 1_500_000);
    assert_eq!(
        wire(kinds[10].clone())["context"],
        json!({"used": 13, "window": 200_000})
    );
    assert_eq!(wire(kinds[11].clone())["reason"], "overflow");
    let mut legacy = wire(kinds[11].clone());
    assert_eq!(
        legacy.as_object_mut().unwrap().remove("method"),
        Some(json!("dropped"))
    );
    let event: Event = serde_json::from_value(legacy).unwrap();
    assert!(matches!(
        event.kind,
        EventKind::Compacted {
            method: engine::CompactMethod::Summary,
            ..
        }
    ));
    // An attached image: its bytes stay out of the event, `output` still says what it is.
    let finished = wire(kinds[13].clone());
    assert_eq!(finished["type"], "tool_call_finished");
    assert_eq!(finished["outcome"]["elapsed_us"], 4200);
    assert_eq!(finished["outcome"]["output"]["image"]["mime"], "image/png");
    assert!(finished["outcome"].get("image").is_none(), "{finished}");
    assert!(!finished.to_string().contains("iVBORw0KGgo"), "{finished}");
    let back: Event = serde_json::from_value(finished).unwrap();
    let EventKind::ToolCallFinished { outcome, .. } = back.kind else {
        panic!("{:?}", back.kind)
    };
    assert!(outcome.image.is_none());
    assert_eq!(
        wire(kinds[19].clone()),
        json!({"session": "s1", "seq": 1, "at_us": 0, "type": "notice", "notice": "refused", "category": "cyber"})
    );
    assert_eq!(wire(kinds[22].clone())["failure"], "rate_limited");
    assert_eq!(
        wire(kinds[25].clone()),
        json!({"session": "s1", "seq": 1, "at_us": 0, "type": "tool_call_waiting", "id": "c1", "name": "lookup", "input": {"q": "x"}})
    );
    assert_eq!(
        wire(kinds[26].clone()),
        json!({"session": "s1", "seq": 1, "at_us": 0, "type": "sandbox_stopped", "id": "sb-1", "reason": "idle"})
    );
}

/// A model that streams `deltas` text deltas, then waits for a permit of `gate`, then
/// answers with their text.
struct Chatty {
    deltas: usize,
    gate: Arc<tokio::sync::Semaphore>,
}

impl LlmClient for Chatty {
    fn model(&self) -> &str {
        "chatty"
    }
    fn send(&self, _req: &Request<'_>) -> LlmStream {
        let (deltas, gate) = (self.deltas, self.gate.clone());
        LlmStream::spawn(move |mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            tx.on_event(LlmEvent::FirstByte);
            tx.on_event(LlmEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            });
            for _ in 0..deltas {
                tx.on_event(LlmEvent::TextDelta("x".into()));
            }
            gate.acquire().await.expect("gate open").forget();
            let block = text(&"x".repeat(deltas));
            tx.on_event(LlmEvent::BlockStop {
                index: 0,
                block: block.clone(),
                invalid_input: None,
            });
            Ok(reply(vec![block], "end_turn"))
        })
    }
}

/// Everything a reader gets, through its end.
fn drain(mut events: Events) -> tokio::task::JoinHandle<Vec<Value>> {
    tokio::spawn(async move {
        let mut out = Vec::new();
        while let Some(ev) = tokio::time::timeout(DEADLINE, events.recv())
            .await
            .expect("the reader ends before the deadline")
        {
            out.push(serde_json::to_value(&ev).unwrap());
        }
        out
    })
}

fn seqs(evs: &[Value]) -> Vec<u64> {
    evs.iter().map(|e| e["seq"].as_u64().unwrap()).collect()
}

/// Readers attached before, during and after a turn, and after the session closed, from the
/// start and from event `n`, each read the same stream: in order, no gap, no duplicate,
/// through `closed`. The turn is held open by the model until the test lets it go, so
/// "during" is a fact, not a timing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_reader_sees_the_same_stream_wherever_and_whenever_it_attaches() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let llm = Arc::new(Chatty {
        deltas: 5,
        gate: gate.clone(),
    });
    let mut r = rig(llm, Arc::new(FakeExecutor::new()));
    let n = 3;
    let pair = |e: &EngineHandle| (drain(e.subscribe(0)), drain(e.subscribe(n)));
    let before = pair(&r.engine);
    r.engine.prompt("hi").unwrap();
    r.until(|k| matches!(k, EventKind::TextDelta { .. })).await;
    let during = pair(&r.engine);
    gate.add_permits(1);
    r.finish().await;
    let after = pair(&r.engine);
    let engine = r.engine.clone();
    // The first reader ends after `closed`, like every other (`close` checks it).
    let seen = r.close().await;
    let closed = pair(&engine);

    let all: Vec<Value> = seen
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    let last = all.len() as u64;
    assert_eq!(seqs(&all), (1..=last).collect::<Vec<_>>());
    assert_eq!(all.last().unwrap()["type"], "closed");
    assert!(last > n + 5, "{all:?}");
    for (when, (from_start, from_n)) in [
        ("before", before),
        ("during", during),
        ("after", after),
        ("closed", closed),
    ] {
        assert_eq!(from_start.await.unwrap(), all, "from 0, attached {when}");
        assert_eq!(
            from_n.await.unwrap(),
            all[n as usize..],
            "from {n}, attached {when}"
        );
    }
    // A reader past the end has nothing to wait for either.
    assert!(drain(engine.subscribe(last + 5)).await.unwrap().is_empty());
}

/// `try_recv` drains what is there without waiting, and says when the stream is over.
#[tokio::test]
async fn try_recv_reads_what_is_there_and_reports_the_end() {
    use sandcrab_agent::engine::TryRecvError;
    let gate = Arc::new(tokio::sync::Semaphore::new(1));
    let mut r = rig(
        Arc::new(Chatty { deltas: 2, gate }),
        Arc::new(FakeExecutor::new()),
    );
    r.turn("hi").await;
    let mut late = r.engine.subscribe(0);
    let mut got = Vec::new();
    while let Ok(ev) = late.try_recv() {
        got.push(ev.seq);
    }
    assert_eq!(got, (1..=r.seen.len() as u64).collect::<Vec<_>>());
    assert!(matches!(late.try_recv(), Err(TryRecvError::Empty)));
    let seen = r.close().await;
    while let Ok(ev) = late.try_recv() {
        got.push(ev.seq);
    }
    assert_eq!(got, (1..=seen.len() as u64).collect::<Vec<_>>());
    assert!(matches!(late.try_recv(), Err(TryRecvError::Disconnected)));
}

/// A session whose caller runs `lookup` and `fetch` itself.
fn caller_rig(
    llm: Arc<ScriptedLlm>,
    exec: Arc<FakeExecutor>,
    tune: impl FnOnce(&mut EngineConfig),
) -> Rig {
    let mut cfg = EngineConfig::new(llm, exec, "sys", Vec::new());
    cfg.caller_tools = ["lookup", "fetch"].map(str::to_owned).into();
    tune(&mut cfg);
    rig_with(cfg)
}

fn waiting_id(ev: &Event) -> String {
    match &ev.kind {
        EventKind::ToolCallWaiting { id, .. } => id.clone(),
        other => panic!("{other:?}"),
    }
}

fn finished_outcome(ev: Event) -> Arc<sandcrab_agent::tools::ToolOutcome> {
    match ev.kind {
        EventKind::ToolCallFinished { outcome, .. } => outcome,
        other => panic!("{other:?}"),
    }
}

/// The tool results the model got in its last request, as `(id, content, is_error)`.
fn last_results(llm: &ScriptedLlm) -> Vec<(String, Value, bool)> {
    let reqs = llm.requests();
    let msgs = reqs.last().unwrap();
    msgs.last().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["tool_use_id"].as_str().unwrap().to_owned(),
                b["content"].clone(),
                b["is_error"] == true,
            )
        })
        .collect()
}

/// A caller-only round never asks for the sandbox: the call is announced, waits, and the
/// turn goes on in place with the answer.
#[tokio::test]
async fn a_caller_tool_call_waits_for_its_answer_without_the_sandbox() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("c1", "lookup", json!({"q": "x"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    // The sandbox never comes up: a round that waited for it would never end.
    let exec = Arc::new(FakeExecutor::not_ready());
    let mut r = caller_rig(llm.clone(), exec.clone(), |_| {});
    r.engine.prompt("go").unwrap();
    let ev = r
        .until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    match &ev.kind {
        EventKind::ToolCallWaiting { id, name, input } => {
            assert_eq!(
                (id.as_str(), name.as_str(), input),
                ("c1", "lookup", &json!({"q": "x"}))
            );
        }
        _ => unreachable!(),
    }
    r.engine
        .submit_tool_result("c1", json!("the answer is \"42\""), false)
        .unwrap();
    let o = finished_outcome(
        r.until(|k| matches!(k, EventKind::ToolCallFinished { .. }))
            .await,
    );
    assert_eq!((o.id.as_str(), o.is_error, o.fatal), ("c1", false, false));
    assert_eq!(o.output, json!("the answer is \"42\""));
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    // A plain string reaches the model as it is.
    assert_eq!(
        last_results(&llm),
        [("c1".to_owned(), json!("the answer is \"42\""), false)]
    );
    assert!(exec.calls().is_empty());
    let names = r.names();
    assert!(
        !names
            .iter()
            .any(|n| n == "tool_started:c1" || n == "sandbox_ready"),
        "{names:?}"
    );
    assert_eq!(done.timings.tools().count(), 1);
    assert_eq!(done.timings.steps[0].sandbox_wait_us / 1000, 0);
    r.close().await;
}

/// A caller's answer is held to the same room as any tool result.
#[tokio::test]
async fn a_large_caller_answer_is_cut_like_any_tool_result() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("c1", "fetch", json!({}))], "tool_use"),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let mut r = caller_rig(llm.clone(), Arc::new(FakeExecutor::new()), |c| {
        c.context.max_result_bytes = 8 * 1024;
    });
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    let big = "line of output\n".repeat(10_000);
    r.engine
        .submit_tool_result("c1", json!(big), false)
        .unwrap();
    let o = finished_outcome(
        r.until(|k| matches!(k, EventKind::ToolCallFinished { .. }))
            .await,
    );
    let cut = o.output.as_str().unwrap();
    assert!(cut.len() < 8 * 1024, "{}", cut.len());
    assert!(cut.contains("[truncated: "), "{cut}");
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(last_results(&llm)[0].1, json!(cut));
    r.close().await;
}

/// Several caller calls wait together and take their answers in any order; a mixed round
/// runs the sandbox calls meanwhile. Results go back in call order.
#[tokio::test]
async fn caller_calls_are_answered_in_any_order_beside_sandbox_calls() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("c1", "lookup", json!({"q": 1})),
                tool_use("t1", "bash", json!({"command": "ls"})),
                tool_use("c2", "fetch", json!({"u": 2})),
                tool_use("c3", "lookup", json!({"q": 3})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let mut r = caller_rig(llm.clone(), exec.clone(), |_| {});
    use sandcrab_agent::serve::{translate::ResponseTranslator, wire::CreateResponseRequest};
    let request = CreateResponseRequest::parse(
        br#"{"tools":[
        {"type":"function","name":"lookup"},{"type":"function","name":"fetch"}
    ]}"#,
    )
    .unwrap();
    let mut first = ResponseTranslator::new("resp_one", "fake", 1, &request);
    r.engine.prompt("go").unwrap();
    let mut waiting = Vec::new();
    let mut bash_done = false;
    while waiting.len() < 3 || !bash_done {
        let ev = r.next().await;
        first.push(&ev);
        match &ev.kind {
            EventKind::ToolCallWaiting { .. } => waiting.push(waiting_id(&ev)),
            // The sandbox call finished while every caller call is still unanswered.
            EventKind::ToolCallFinished { outcome, .. } => {
                assert_eq!(outcome.id, "t1");
                bash_done = true;
            }
            _ => {}
        }
    }
    assert_eq!(waiting, ["c1", "c2", "c3"]);
    assert_eq!(first.waiting_call_ids(), waiting);
    let wire = json!(first.response());
    assert_eq!(wire["status"], "completed");
    assert_eq!(wire["output"][0]["type"], "mcp_call");
    assert_eq!(wire["output"][3]["call_id"], "c3");
    let follow_up =
        CreateResponseRequest::parse(br#"{"previous_response_id":"resp_one"}"#).unwrap();
    let mut second = ResponseTranslator::new("resp_two", "fake", 2, &follow_up);

    r.engine
        .submit_tool_result("c3", json!("three"), false)
        .unwrap();
    r.engine
        .submit_tool_result("c1", json!({"rows": [1]}), false)
        .unwrap();
    r.engine
        .submit_tool_result("c2", json!("gone"), true)
        .unwrap();
    while !second.is_terminal() {
        second.push(&r.next().await);
    }
    let wire = json!(second.response());
    assert_eq!(wire["status"], "completed");
    assert_eq!(wire["output"].as_array().unwrap().len(), 1);
    assert_eq!(wire["output"][0]["content"][0]["text"], "ok");
    let finished: Vec<String> = r
        .names()
        .into_iter()
        .filter(|n| n.starts_with("tool_finished"))
        .collect();
    assert_eq!(
        finished,
        [
            "tool_finished:t1",
            "tool_finished:c3",
            "tool_finished:c1",
            "tool_finished:c2"
        ]
    );
    let results = last_results(&llm);
    let ids: Vec<&str> = results.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(ids, ["c1", "t1", "c2", "c3"]);
    assert_eq!(results[0].1, json!(r#"{"rows":[1]}"#));
    assert_eq!(results[2], ("c2".to_owned(), json!("gone"), true));
    assert_eq!(results[3].1, json!("three"));
    assert_eq!(
        exec.calls(),
        [("bash".to_owned(), json!({"command": "ls"}))]
    );
    r.close().await;
}

/// No answer within the timeout: the call is a recoverable error the model sees, and the
/// turn goes on. An answer after that is refused.
#[tokio::test]
async fn an_unanswered_caller_call_times_out_and_the_turn_goes_on() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("c1", "lookup", json!({}))], "tool_use"),
        reply(vec![text("I will do without it")], "end_turn"),
    ]));
    let mut r = caller_rig(llm.clone(), Arc::new(FakeExecutor::not_ready()), |c| {
        c.caller_tool_timeout = Duration::from_millis(50);
    });
    let done = r.turn("go").await;
    assert_eq!(done.outcome, TurnOutcome::Done);
    let results = last_results(&llm);
    assert_eq!(results.len(), 1);
    assert!(results[0].2, "an error");
    let err: Value = serde_json::from_str(results[0].1.as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], "caller_tool_timeout");
    let o = r
        .seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .unwrap();
    assert!(o.is_error && !o.fatal);
    assert!(o.elapsed >= Duration::from_millis(50), "{:?}", o.elapsed);

    r.engine
        .submit_tool_result("c1", json!("late"), false)
        .unwrap();
    let e = r.until(|k| matches!(k, EventKind::Error { .. })).await;
    assert!(
        matches!(&e.kind, EventKind::Error { message } if message.contains("no tool call `c1` waits")),
        "{e:?}"
    );
    // The session is fine.
    assert_eq!(r.history().await.len(), 4);
    r.close().await;
}

/// A cancel stops the wait at once, whatever `cancel_wait` is; a close does too.
#[tokio::test]
async fn cancel_or_close_ends_the_wait_for_a_caller_answer_at_once() {
    let script = || {
        Arc::new(ScriptedLlm::new(vec![
            reply(vec![tool_use("c1", "lookup", json!({}))], "tool_use"),
            reply(vec![text("ok")], "end_turn"),
        ]))
    };
    // Waits far longer than the test's deadline: only the cancel ends them.
    let slow = |c: &mut EngineConfig| {
        c.cancel_wait = Duration::from_secs(3600);
        c.caller_tool_timeout = Duration::from_secs(3600);
    };
    let mut r = caller_rig(script(), Arc::new(FakeExecutor::not_ready()), slow);
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(
        done.in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![("c1".into(), "lookup".into())],
            unconfirmed: Vec::new(),
        })
    );
    let h = r.history().await;
    let res = result_json(&h.last().unwrap()["content"][0]);
    assert_eq!(res["error"]["code"], "interrupted");
    // The call no longer waits.
    r.engine
        .submit_tool_result("c1", json!("late"), false)
        .unwrap();
    r.until(|k| matches!(k, EventKind::Error { .. })).await;
    r.close().await;

    let mut r = caller_rig(script(), Arc::new(FakeExecutor::not_ready()), slow);
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    let all = r.close().await;
    let names: Vec<String> = all.iter().map(|e| name(&e.kind)).collect();
    assert_eq!(names[names.len() - 2..], ["turn_finished:1", "closed"]);
}

/// An answer taken just before a second cancel stops the turn without waiting is the
/// call's result: the forced stop drops the waiting call, not the answer it was handed.
///
/// The answer and both cancels are queued at once. The engine task handles them without
/// yielding, so on this single-threaded runtime the call's task never runs between the
/// answer and the forced stop.
#[tokio::test]
async fn an_answer_taken_before_a_forced_cancel_is_the_result() {
    let llm = Arc::new(ScriptedLlm::new(vec![reply(
        vec![tool_use("c1", "lookup", json!({}))],
        "tool_use",
    )]));
    let mut r = caller_rig(llm, Arc::new(FakeExecutor::not_ready()), |c| {
        c.cancel_wait = Duration::from_secs(3600);
        c.caller_tool_timeout = Duration::from_secs(3600);
    });
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    r.engine
        .submit_tool_result("c1", json!("taken"), false)
        .unwrap();
    r.engine.cancel().unwrap();
    r.engine.cancel().unwrap();
    let done = r.finish().await;
    assert_eq!(done.outcome, TurnOutcome::Interrupted);
    assert_eq!(
        done.in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![("c1".into(), "lookup".into())],
            unconfirmed: Vec::new(),
        })
    );
    let o = r
        .seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!o.is_error, "a taken answer was dropped: {}", o.output);
    assert_eq!(o.output, json!("taken"));
    let h = r.history().await;
    assert_eq!(h.last().unwrap()["content"][0]["content"], json!("taken"));
    // The caller was told the answer was taken: no error for it.
    assert!(
        !r.seen
            .iter()
            .any(|e| matches!(e.kind, EventKind::Error { .. })),
        "{:?}",
        r.names()
    );
    r.close().await;
}

/// Answers no call waits for are refused and change nothing: between turns, an unknown
/// id during a turn, and a second answer to one call.
#[tokio::test]
async fn answers_no_call_waits_for_are_refused() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("c1", "lookup", json!({}))], "tool_use"),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let mut r = caller_rig(llm.clone(), Arc::new(FakeExecutor::new()), |_| {});
    let error = |ev: Event| match ev.kind {
        EventKind::Error { message } => message,
        other => panic!("{other:?}"),
    };
    r.until(|k| matches!(k, EventKind::Ready { .. })).await;
    r.engine
        .submit_tool_result("c1", json!("early"), false)
        .unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(
        e.starts_with("`tool_result` rejected: no tool call `c1` waits"),
        "{e}"
    );

    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    r.engine
        .submit_tool_result("nope", json!("x"), false)
        .unwrap();
    let e = error(r.until(|k| matches!(k, EventKind::Error { .. })).await);
    assert!(e.contains("no tool call `nope` waits"), "{e}");
    r.engine
        .submit_tool_result("c1", json!("first"), false)
        .unwrap();
    r.engine
        .submit_tool_result("c1", json!("second"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(
        last_results(&llm),
        [("c1".to_owned(), json!("first"), false)]
    );
    let errors = r
        .seen
        .iter()
        .filter(|e| matches!(&e.kind, EventKind::Error { message } if message.contains("no tool call `c1` waits")))
        .count();
    // The early one and the second answer.
    assert_eq!(errors, 2);
    r.close().await;
}

/// Two calls of one response with one id: only the first waits, the other is answered as
/// not run, so an answer cannot go to the wrong one.
#[tokio::test]
async fn a_repeated_caller_call_id_is_not_run() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("c1", "lookup", json!({"q": 1})),
                tool_use("c1", "lookup", json!({"q": 2})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let mut r = caller_rig(llm.clone(), Arc::new(FakeExecutor::new()), |_| {});
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    r.engine
        .submit_tool_result("c1", json!("one"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    let results = last_results(&llm);
    assert_eq!(results[0], ("c1".to_owned(), json!("one"), false));
    assert!(results[1].2);
    let err: Value = serde_json::from_str(results[1].1.as_str().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], "duplicate_call_id");
    assert_eq!(
        r.names().iter().filter(|n| *n == "tool_waiting:c1").count(),
        1
    );
    r.close().await;
}

// ---- A lazy sandbox: started by the first call that needs it, stopped while idle (#72) ----

const IDLE: Duration = Duration::from_secs(5);

/// A session on a lazy fake whose caller runs `lookup` and whose host answers `web_search`
/// (an MCP tool, say); `idle`: [`EngineConfig::sandbox_idle_timeout`].
fn lazy_rig(llm: Arc<ScriptedLlm>, exec: Arc<FakeExecutor>, idle: Option<Duration>) -> Rig {
    caller_rig(llm, exec, |cfg| {
        cfg.caller_tools = ["lookup"].map(str::to_owned).into();
        cfg.sandbox_idle_timeout = idle;
    })
}

fn lazy_exec() -> Arc<FakeExecutor> {
    Arc::new(FakeExecutor::lazy().host_tool("web_search"))
}

fn ready_ids(r: &Rig) -> Vec<String> {
    r.seen
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SandboxReady { info } => Some(info.id.clone()),
            _ => None,
        })
        .collect()
}

/// The first user message of the last request, as text blocks.
fn last_prompt_texts(llm: &ScriptedLlm) -> Vec<String> {
    let reqs = llm.requests();
    let msgs = reqs.last().unwrap();
    let prompt = msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "user" && m["content"][0]["type"] != "tool_result")
        .unwrap();
    match &prompt["content"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
            .collect(),
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn catalog_search_validation_and_host_dispatch_keep_a_lazy_sandbox_cold() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("s", "tool_search", json!({"query":"lookup"}))],
            "tool_use",
        ),
        reply(
            vec![
                tool_use(
                    "bad",
                    "tool_call",
                    json!({"name":"process_start","arguments":42}),
                ),
                tool_use("m", "tool_call", json!({"name":"mcp__app__lookup"})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::lazy().host_tool("mcp__app__lookup"));
    let mut r = caller_rig(model, exec.clone(), |cfg| {
        let mut defs = sandcrab_agent::tools::anthropic_tools(&sandcrab_sdk::tool_definitions());
        defs.push(json!({"name":"mcp__app__lookup","description":"lookup","input_schema":{"type":"object"}}));
        let (catalog, tools) = sandcrab_agent::catalog::ToolCatalog::build(
            defs,
            &[(
                "mcp__app__lookup".to_owned(),
                ("app".to_owned(), "lookup".to_owned()),
            )]
            .into(),
        );
        cfg.tools = tools;
        cfg.deferred = Some(Arc::new(catalog));
    });
    assert_eq!(r.turn("lookup").await.outcome, TurnOutcome::Done);
    assert_eq!(exec.starts(), 0);
    assert_eq!(exec.calls().len(), 1);
    r.close().await;
}

/// The constructor never builds a catalog: a library caller's tool list is sent as given.
#[tokio::test]
async fn a_config_keeps_the_callers_tools_and_has_no_implicit_catalog() {
    let defs = sandcrab_agent::tools::anthropic_tools(&sandcrab_sdk::tool_definitions());
    assert!(defs.iter().any(|t| t["name"] == "process_start"));
    let model = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let exec = Arc::new(FakeExecutor::new());
    let cfg = EngineConfig::new(model.clone(), exec, "sys", defs.clone());
    assert_eq!(cfg.tools, defs);
    assert!(cfg.deferred.is_none());
    let mut r = rig_with(cfg);
    assert_eq!(r.turn("hi").await.outcome, TurnOutcome::Done);
    assert_eq!(model.request_tools.lock().unwrap()[0], defs);
    r.close().await;
}

/// Text, a caller tool and a host tool: none of them starts a sandbox.
#[tokio::test]
async fn a_lazy_session_starts_no_sandbox_for_text_caller_or_host_rounds() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![text("hello")], "end_turn"),
        reply(
            vec![
                tool_use("c1", "lookup", json!({"q": "x"})),
                tool_use("m1", "web_search", json!({"q": "y"})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = lazy_exec();
    let mut r = lazy_rig(llm, exec.clone(), None);
    assert_eq!(r.turn("hi").await.outcome, TurnOutcome::Done);
    r.engine.prompt("look it up").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    r.engine
        .submit_tool_result("c1", json!("42"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(exec.starts(), 0);
    assert_eq!(exec.calls().len(), 1, "the host tool ran");
    let seen = r.close().await;
    assert!(
        !seen.iter().any(|e| matches!(
            e.kind,
            EventKind::SandboxReady { .. } | EventKind::SandboxFailed { .. }
        )),
        "{:?}",
        seen.iter().map(|e| name(&e.kind)).collect::<Vec<_>>()
    );
    match &seen.last().unwrap().kind {
        EventKind::Closed {
            sandbox,
            destroy_error,
        } => assert_eq!((sandbox, destroy_error), (&None, &None)),
        other => panic!("{other:?}"),
    }
    assert_eq!(exec.starts(), 0, "closing a cold session starts nothing");
}

/// Two sandbox calls in one step: one start, one `SandboxReady`, before the calls start.
#[tokio::test]
async fn the_first_sandbox_call_starts_one_sandbox() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![text("hello")], "end_turn"),
        reply(
            vec![
                tool_use("t1", "bash", json!({"command": "ls"})),
                tool_use("t2", "bash", json!({"command": "pwd"})),
            ],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
        reply(
            vec![tool_use("t3", "bash", json!({"command": "id"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = lazy_exec();
    let mut r = lazy_rig(llm, exec.clone(), None);
    assert_eq!(r.turn("hi").await.outcome, TurnOutcome::Done);
    assert_eq!(exec.starts(), 0);
    assert_eq!(r.turn("go").await.outcome, TurnOutcome::Done);
    assert_eq!(r.turn("again").await.outcome, TurnOutcome::Done);
    assert_eq!(exec.starts(), 1);
    assert_eq!(ready_ids(&r), ["fake-sandbox-1"]);
    let names = r.names();
    let turn = names.iter().position(|n| n == "turn_started:2").unwrap();
    let ready = names.iter().position(|n| n == "sandbox_ready").unwrap();
    let started = names.iter().position(|n| n == "tool_started:t1").unwrap();
    assert!(turn < ready && ready < started, "{names:?}");
    let seen = r.close().await;
    match &seen.last().unwrap().kind {
        EventKind::Closed { sandbox, .. } => {
            assert_eq!(sandbox.as_deref(), Some("fake-sandbox-1"));
        }
        other => panic!("{other:?}"),
    }
}

/// A lazy start that fails ends the turn that needed it, and says so.
#[tokio::test]
async fn a_failed_lazy_start_ends_the_turn() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![text("hello")], "end_turn"),
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
    ]));
    let exec = lazy_exec();
    exec.set_ready(Err("no such template".into()));
    let mut r = lazy_rig(llm, exec.clone(), None);
    assert_eq!(r.turn("hi").await.outcome, TurnOutcome::Done);
    let done = r.turn("go").await;
    assert_eq!(
        done.outcome,
        TurnOutcome::SandboxLost("no such template".into())
    );
    let names = r.names();
    assert_eq!(
        names.iter().filter(|n| *n == "sandbox_failed").count(),
        1,
        "{names:?}"
    );
    // Not at startup, as an eager session reports it: in the turn that needed it.
    let turn = names.iter().position(|n| n == "turn_started:2").unwrap();
    let failed = names.iter().position(|n| n == "sandbox_failed").unwrap();
    assert!(turn < failed, "{names:?}");
    r.close().await;
}

/// Idle past the timeout: stopped once, with an event; the next prompt carries the note and
/// its sandbox call starts a new sandbox.
#[tokio::test(start_paused = true)]
async fn an_idle_sandbox_is_stopped_and_the_next_call_starts_a_new_one() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
        reply(
            vec![tool_use("t2", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = lazy_exec();
    let mut r = lazy_rig(llm.clone(), exec.clone(), Some(IDLE));
    assert_eq!(r.turn("go").await.outcome, TurnOutcome::Done);
    let ended = tokio::time::Instant::now();
    let ev = r
        .until(|k| matches!(k, EventKind::SandboxStopped { .. }))
        .await;
    assert!(ended.elapsed() >= IDLE, "{:?}", ended.elapsed());
    match ev.kind {
        EventKind::SandboxStopped { id, reason } => {
            assert_eq!(id, "fake-sandbox-1");
            assert_eq!(reason, engine::SandboxStopReason::Idle);
        }
        _ => unreachable!(),
    }
    assert_eq!(exec.stops(), 1);
    // Stopped once: idle for much longer, nothing more happens.
    tokio::time::sleep(IDLE * 10).await;
    assert!(matches!(
        r.events.try_recv(),
        Err(engine::TryRecvError::Empty)
    ));
    assert_eq!(exec.stops(), 1);

    assert_eq!(r.turn("again").await.outcome, TurnOutcome::Done);
    assert_eq!(
        last_prompt_texts(&llm),
        [engine::IDLE_RESTART_NOTE, "again"]
    );
    assert_eq!(ready_ids(&r), ["fake-sandbox-1", "fake-sandbox-2"]);
    assert_eq!(exec.starts(), 2);
    // Only once: the prompt after that has no note.
    let seen = r.close().await;
    match &seen.last().unwrap().kind {
        EventKind::Closed { sandbox, .. } => {
            assert_eq!(sandbox.as_deref(), Some("fake-sandbox-2"));
        }
        other => panic!("{other:?}"),
    }
}

/// The timer runs only between turns, from the end of the last one; a session whose
/// sandbox is not up has nothing to stop.
#[tokio::test(start_paused = true)]
async fn the_idle_timer_never_fires_during_a_turn() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![text("hello")], "end_turn"),
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(
            vec![tool_use("c1", "lookup", json!({"q": "x"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(
        FakeExecutor::lazy()
            .host_tool("web_search")
            .slow("bash", IDLE * 3),
    );
    let mut r = lazy_rig(llm.clone(), exec.clone(), Some(IDLE));
    // No sandbox yet: idle for long, nothing is stopped.
    assert_eq!(r.turn("hi").await.outcome, TurnOutcome::Done);
    tokio::time::sleep(IDLE * 10).await;
    assert!(matches!(
        r.events.try_recv(),
        Err(engine::TryRecvError::Empty)
    ));

    // A turn that runs for many timeouts: a slow sandbox call, then a caller call answered
    // late.
    r.engine.prompt("work").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    tokio::time::sleep(IDLE * 3).await;
    r.engine
        .submit_tool_result("c1", json!("42"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    let ended = tokio::time::Instant::now();
    assert_eq!(exec.stops(), 0, "stopped during the turn");
    r.until(|k| matches!(k, EventKind::SandboxStopped { .. }))
        .await;
    assert!(ended.elapsed() >= IDLE, "{:?}", ended.elapsed());
    assert_eq!(exec.stops(), 1);
    let names = r.names();
    let finished = names.iter().position(|n| n == "turn_finished:2").unwrap();
    assert_eq!(names[finished + 1], "sandbox_stopped", "{names:?}");
    // An idle-stopped session closes with nothing to destroy, and starts nothing.
    let seen = r.close().await;
    match &seen.last().unwrap().kind {
        EventKind::Closed {
            sandbox,
            destroy_error,
        } => assert_eq!((sandbox, destroy_error), (&None, &None)),
        other => panic!("{other:?}"),
    }
    assert_eq!(exec.starts(), 1);
}

/// An eager executor is reported at startup, as before; the engine never stops it.
#[tokio::test(start_paused = true)]
async fn an_eager_sandbox_is_never_stopped_idle() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let mut r = lazy_rig(llm, exec, Some(IDLE));
    assert_eq!(r.turn("go").await.outcome, TurnOutcome::Done);
    tokio::time::sleep(IDLE * 10).await;
    assert!(matches!(
        r.events.try_recv(),
        Err(engine::TryRecvError::Empty)
    ));
    assert_eq!(ready_ids(&r), ["fake-sandbox"]);
    r.close().await;
}

/// A turn cancelled while its sandbox starts (`start` long): the sandbox comes up anyway,
/// unused and never reported. The idle stop removes it without an event, and the next prompt
/// has no note.
async fn an_unused_sandbox_is_stopped_quietly(start: Duration) {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        ),
        reply(vec![text("ok")], "end_turn"),
    ]));
    let exec = Arc::new(FakeExecutor::lazy().slow_start(start));
    let mut r = lazy_rig(llm.clone(), exec.clone(), Some(IDLE));
    r.engine.prompt("go").unwrap();
    while exec.starts() == 0 {
        tokio::task::yield_now().await;
    }
    r.engine.cancel().unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Interrupted);
    tokio::time::sleep(start + IDLE * 10).await;
    assert_eq!(exec.stops(), 1, "the unused sandbox is stopped");
    assert!(
        matches!(r.events.try_recv(), Err(engine::TryRecvError::Empty)),
        "{:?}",
        r.names()
    );
    assert_eq!(r.turn("again").await.outcome, TurnOutcome::Done);
    assert_eq!(last_prompt_texts(&llm), ["again"]);
    assert!(ready_ids(&r).is_empty(), "{:?}", r.names());
    assert_eq!(exec.starts(), 1);
    r.close().await;
}

/// The start ends before the idle timeout: the first idle stop finds the sandbox up.
#[tokio::test(start_paused = true)]
async fn an_unreported_sandbox_is_stopped_quietly() {
    an_unused_sandbox_is_stopped_quietly(IDLE / 2).await;
}

/// The start outlasts the idle timeout (several times over): each idle stop before it ends
/// finds the sandbox still starting and keeps it, quietly, and the session goes on counting.
/// Once it is up and idle for the timeout, it is stopped.
#[tokio::test(start_paused = true)]
async fn an_idle_stop_that_finds_the_sandbox_starting_tries_again() {
    an_unused_sandbox_is_stopped_quietly(IDLE * 3 / 2).await;
    an_unused_sandbox_is_stopped_quietly(IDLE * 7 / 2).await;
}

#[tokio::test]
async fn continue_uses_the_existing_user_message() {
    let llm = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let history = vec![
        json!({"role":"user","content":"weather"}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"weather","input":{}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"sunny"}]}),
    ];
    let mut r = resumed(llm.clone(), history.clone());
    r.engine.continue_turn().unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(llm.requests()[0], history);
    r.engine.continue_turn().unwrap();
    r.until(|e| matches!(e, EventKind::Error { .. })).await;
    r.close().await;
}

// ---- The window a provider states (OpenCode Go's model list) ----

/// A model client that says what window its model has, as the OpenCode Go client does.
struct Stated {
    inner: ScriptedLlm,
    window: Option<u64>,
}

impl LlmClient for Stated {
    fn model(&self) -> &str {
        "kimi-k3"
    }
    fn context_window(&self) -> Option<u64> {
        self.window
    }
    fn send(&self, req: &Request<'_>) -> LlmStream {
        self.inner.send(req)
    }
}

#[tokio::test]
async fn the_window_a_provider_states_is_the_one_the_session_reports() {
    for (stated, expected) in [(Some(1_048_576), 1_048_576), (None, 128_000)] {
        let llm = Arc::new(Stated {
            inner: ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]),
            window: stated,
        });
        let mut r = rig(llm, Arc::new(FakeExecutor::new()));
        r.engine.prompt("q").unwrap();
        let ev = r.until(|k| matches!(k, EventKind::Usage { .. })).await.kind;
        let EventKind::Usage { context, .. } = ev else {
            unreachable!()
        };
        assert_eq!(context.window, expected, "stated {stated:?}");
        r.finish().await;
        r.close().await;
    }
}

/// Send a steer now, in order with the other operations; its answer comes later.
fn steer(r: &Rig, content: &str) -> tokio::sync::oneshot::Receiver<Steered> {
    let (reply, result) = tokio::sync::oneshot::channel();
    r.engine
        .send(Op::Steer {
            content: content.into(),
            reply,
        })
        .unwrap();
    result
}

async fn answer(result: tokio::sync::oneshot::Receiver<Steered>) -> Steered {
    tokio::time::timeout(DEADLINE, result)
        .await
        .expect("an answer before the deadline")
        .expect("every steer is answered")
}

/// A session whose tool `ask` waits until the test answers it, so that a test decides what
/// arrives while the tool calls run.
fn asking(llm: &Arc<ScriptedLlm>, change: impl FnOnce(&mut EngineConfig)) -> Rig {
    let exec = Arc::new(FakeExecutor::new());
    let mut cfg = EngineConfig::new(llm.clone(), exec, "sys", Vec::new());
    cfg.caller_tools.insert("ask".into());
    change(&mut cfg);
    rig_with(cfg)
}

fn ask() -> Response {
    reply(vec![tool_use("c1", "ask", json!({}))], "tool_use")
}

fn done() -> Response {
    reply(vec![text("done")], "end_turn")
}

fn user(content: &str) -> Value {
    json!({"role": "user", "content": content})
}

async fn waiting(r: &mut Rig) {
    r.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
}

#[tokio::test]
async fn steers_during_tool_calls_reach_the_model_after_their_results_in_order() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                tool_use("t1", "bash", json!({"command": "ls"})),
                tool_use("c1", "ask", json!({})),
            ],
            "tool_use",
        ),
        done(),
    ]));
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    waiting(&mut r).await;
    let first = steer(&r, "first");
    // Taken back before the boundary: it goes nowhere.
    drop(steer(&r, "never mind"));
    let second = steer(&r, "second");
    r.engine
        .submit_tool_result("c1", json!("yes"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(answer(first).await, Steered::Taken);
    assert_eq!(answer(second).await, Steered::Taken);

    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1];
    assert_eq!(sent.len(), 5, "{sent:?}");
    assert_eq!(sent[2]["content"][0]["tool_use_id"], "t1");
    assert_eq!(sent[2]["content"][1]["tool_use_id"], "c1");
    assert_eq!(sent[3..], [user("first"), user("second")]);
    r.close().await;
}

#[tokio::test]
async fn a_steer_during_the_last_answer_runs_one_more_step() {
    let llm = Arc::new(
        ScriptedLlm::new(vec![done(), reply(vec![text("and that")], "end_turn")])
            .with_delay(Duration::from_millis(300)),
    );
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    r.until(|k| matches!(k, EventKind::TurnStarted { .. }))
        .await;
    let steered = tokio::time::timeout(DEADLINE, r.engine.steer("also that"))
        .await
        .unwrap();
    assert_eq!(steered, Ok(Steered::Taken));
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    let expected = [
        user("go"),
        json!({"role": "assistant", "content": [text("done")]}),
        user("also that"),
    ];
    assert_eq!(llm.requests()[1], expected);
    assert_eq!(r.history().await.len(), 4);
    let turns = r.names();
    assert_eq!(
        turns.iter().filter(|n| n.starts_with("turn_")).count(),
        2,
        "one turn: {turns:?}"
    );
    r.close().await;
}

#[tokio::test]
async fn a_steer_with_no_turn_running_is_not_taken() {
    let llm = Arc::new(ScriptedLlm::new(vec![done()]));
    let mut r = asking(&llm, |_| {});
    assert_eq!(answer(steer(&r, "early")).await, Steered::NotTaken);
    assert_eq!(r.turn("go").await.outcome, TurnOutcome::Done);
    assert_eq!(answer(steer(&r, "late")).await, Steered::NotTaken);
    assert_eq!(llm.requests(), [vec![user("go")]]);
    assert_eq!(r.history().await.len(), 2);
    let engine = r.engine.clone();
    r.close().await;
    assert_eq!(engine.steer("closed").await, Err(engine::EngineStopped));
}

/// A provider may refuse an empty user message, and the rollback would cost the whole turn.
#[tokio::test]
async fn a_blank_steer_is_not_taken() {
    let llm = Arc::new(ScriptedLlm::new(vec![ask(), done()]));
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    waiting(&mut r).await;
    for blank in ["", " \n\t"] {
        assert_eq!(answer(steer(&r, blank)).await, Steered::NotTaken);
    }
    r.engine
        .submit_tool_result("c1", json!("yes"), false)
        .unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(r.history().await.len(), 4, "prompt, call, result, answer");
    r.close().await;
}

/// The user has just redirected the model: a round repeated after that is not a loop yet.
#[tokio::test]
async fn a_steer_starts_the_count_of_repeated_rounds_again() {
    let llm = Arc::new(ScriptedLlm::new(vec![ask(), ask(), ask()]));
    let mut r = asking(&llm, |cfg| cfg.budget.loop_limit = 2);
    r.engine.prompt("go").unwrap();
    waiting(&mut r).await;
    let steered = steer(&r, "try once more");
    let answer_call = |r: &Rig| {
        r.engine
            .submit_tool_result("c1", json!("no"), false)
            .unwrap();
    };
    answer_call(&r);
    assert_eq!(answer(steered).await, Steered::Taken);
    // The same round again: the second in a row, but the first since the message.
    waiting(&mut r).await;
    answer_call(&r);
    // And once more with no message between: that is a loop.
    waiting(&mut r).await;
    answer_call(&r);
    let outcome = r.finish().await.outcome;
    assert!(
        matches!(outcome, TurnOutcome::LoopDetected(_)),
        "{outcome:?}"
    );
    assert_eq!(llm.requests().len(), 3);
    r.close().await;
}

#[tokio::test]
async fn a_steer_is_not_taken_by_a_compaction() {
    let llm =
        Arc::new(ScriptedLlm::new(vec![done(), done()]).with_delay(Duration::from_millis(300)));
    let mut r = asking(&llm, |_| {});
    r.turn("go").await;
    r.engine.compact().unwrap();
    let steered = answer(steer(&r, "x")).await;
    assert_eq!(steered, Steered::NotTaken);
    // This short conversation may not get smaller: either way the compaction ran and ended.
    r.until(|k| matches!(k, EventKind::Compacted { .. } | EventKind::Error { .. }))
        .await;
    assert_eq!(llm.requests().len(), 2);
    assert!(!json!(llm.requests()).to_string().contains("\"x\""));
    r.close().await;
}

#[tokio::test]
async fn a_steer_waiting_at_a_cancel_or_a_close_is_not_taken() {
    let llm = Arc::new(ScriptedLlm::new(vec![ask(), ask()]));
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    waiting(&mut r).await;
    let steered = steer(&r, "too late");
    r.engine.cancel().unwrap();
    assert_eq!(r.finish().await.outcome, TurnOutcome::Interrupted);
    assert_eq!(answer(steered).await, Steered::NotTaken);
    let history = r.history().await;
    assert_eq!(history.len(), 3, "prompt, call, its result: {history:?}");

    r.engine.prompt("again").unwrap();
    waiting(&mut r).await;
    let steered = steer(&r, "closing");
    r.close().await;
    assert_eq!(answer(steered).await, Steered::NotTaken);
    assert!(!json!(llm.requests()).to_string().contains("too late"));
}

/// At a limit no request follows, so nothing is taken, whether the last step ran tools or
/// gave the answer; and the turn ends as it does without a steer.
#[tokio::test]
async fn a_steer_at_the_step_or_time_limit_is_not_taken() {
    type Limit = fn(&mut EngineConfig);
    let steps: Limit = |cfg| cfg.max_turns = 1;
    let time: Limit = |cfg| cfg.budget.max_wall = Some(Duration::from_millis(200));
    for limit in [steps, time] {
        let llm = Arc::new(ScriptedLlm::new(vec![ask()]));
        let mut r = asking(&llm, limit);
        r.engine.prompt("go").unwrap();
        waiting(&mut r).await;
        let steered = steer(&r, "x");
        tokio::time::sleep(Duration::from_millis(250)).await;
        r.engine
            .submit_tool_result("c1", json!("yes"), false)
            .unwrap();
        let outcome = r.finish().await.outcome;
        assert!(
            matches!(
                outcome,
                TurnOutcome::MaxTurns | TurnOutcome::BudgetExceeded(_)
            ),
            "{outcome:?}"
        );
        assert_eq!(answer(steered).await, Steered::NotTaken);
        assert_eq!(r.history().await.len(), 3);
        r.close().await;

        let llm = Arc::new(ScriptedLlm::new(vec![done()]).with_delay(Duration::from_millis(300)));
        let mut r = asking(&llm, limit);
        r.engine.prompt("go").unwrap();
        let steered = steer(&r, "x");
        assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
        assert_eq!(answer(steered).await, Steered::NotTaken);
        assert_eq!(r.history().await.len(), 2);
        r.close().await;
    }
}

/// A failed request says nothing about a steer still waiting; one taken before it shares
/// the fate of the turn's prompt.
#[tokio::test]
async fn a_steer_and_a_turn_that_fails() {
    let llm = Arc::new(
        ScriptedLlm::with_results(vec![
            Err(bad_request("no")),
            Ok(ask()),
            Err(bad_request("no")),
        ])
        .with_delay(Duration::from_millis(300)),
    );
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    let steered = steer(&r, "x");
    assert!(matches!(r.finish().await.outcome, TurnOutcome::Failed(_)));
    assert_eq!(answer(steered).await, Steered::NotTaken);

    r.engine.prompt("go").unwrap();
    waiting(&mut r).await;
    let steered = steer(&r, "x");
    r.engine
        .submit_tool_result("c1", json!("yes"), false)
        .unwrap();
    assert_eq!(answer(steered).await, Steered::Taken);
    assert!(matches!(r.finish().await.outcome, TurnOutcome::Failed(_)));
    assert!(r.names().contains(&"notice:RolledBack".to_owned()));
    assert!(r.history().await.is_empty(), "prompt and steer are gone");
    r.close().await;
}

/// A paused answer is sent back as it is; the steer waits for the next boundary.
#[tokio::test]
async fn a_steer_waits_while_the_model_pauses() {
    let llm = Arc::new(
        ScriptedLlm::new(vec![
            reply(vec![text("wait")], "pause_turn"),
            done(),
            done(),
        ])
        .with_delay(Duration::from_millis(200)),
    );
    let mut r = asking(&llm, |_| {});
    r.engine.prompt("go").unwrap();
    let steered = steer(&r, "x");
    assert_eq!(r.finish().await.outcome, TurnOutcome::Done);
    assert_eq!(answer(steered).await, Steered::Taken);
    let requests = llm.requests();
    assert_eq!(requests[1].last().unwrap()["role"], "assistant");
    assert_eq!(requests[2].last(), Some(&user("x")));
    r.close().await;
}
