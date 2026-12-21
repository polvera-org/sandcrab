//! The limits of a session, driven through the engine with a scripted model and a fake
//! executor: the context window (compaction, result caps, a provider that says "too long")
//! and what one prompt may spend (retries, tokens, wall time, a loop of identical calls).

use std::sync::Arc;
use std::time::Duration;

use sandcrab_agent::engine::compact::{COMPACT_PROMPT, CONTINUE_NOTE, SUMMARY_OPEN};
use sandcrab_agent::engine::exec::fake::FakeExecutor;
use sandcrab_agent::engine::{
    self, CompactReason, EngineConfig, EngineHandle, Event, EventKind, Events, Notice,
    SessionStorage, TurnOutcome,
};
use sandcrab_agent::llm::fake::{ScriptedLlm, bad_request, reply, text, tool_use};
use sandcrab_agent::llm::{EventSink, LlmClient, LlmError, LlmEvent, LlmStream, Request, Response};
use sandcrab_agent::ports::store::FileSessionStore;
use sandcrab_agent::store::{self, SessionHeader, SessionSpec};
use serde_json::{Value, json};

const DEADLINE: Duration = Duration::from_secs(20);
const TOO_LONG: &str = "prompt is too long: 210000 tokens > 200000 maximum";

struct Rig {
    engine: EngineHandle,
    events: Events,
    seen: Vec<Event>,
}

impl Rig {
    fn start(cfg: EngineConfig) -> Self {
        let (engine, events) = engine::start(cfg);
        Self {
            engine,
            events,
            seen: Vec::new(),
        }
    }

    async fn until(&mut self, stop: impl Fn(&EventKind) -> bool) -> Event {
        loop {
            let ev = tokio::time::timeout(DEADLINE, self.events.recv())
                .await
                .expect("an event before the deadline")
                .expect("the event stream is open");
            self.seen.push(ev.clone());
            if stop(&ev.kind) {
                return ev;
            }
        }
    }

    async fn turn(&mut self, prompt: &str) -> TurnOutcome {
        self.engine.prompt(prompt).unwrap();
        let ev = self
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await;
        match ev.kind {
            EventKind::TurnFinished { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }

    async fn history(&self) -> Vec<Value> {
        tokio::time::timeout(DEADLINE, self.engine.history())
            .await
            .expect("history before the deadline")
            .unwrap()
    }

    async fn close(mut self) {
        self.engine.close().unwrap();
        self.until(|k| matches!(k, EventKind::Closed { .. })).await;
    }

    fn compactions(&self) -> Vec<CompactReason> {
        self.seen
            .iter()
            .filter_map(|e| match e.kind {
                EventKind::Compacted { reason, .. } => Some(reason),
                _ => None,
            })
            .collect()
    }

    fn errors(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }
}

fn call(id: &str, command: &str) -> Response {
    reply(
        vec![tool_use(id, "bash", json!({"command": command}))],
        "tool_use",
    )
}

/// `call` whose request the provider counted as `input` prompt tokens.
fn call_after(id: &str, command: &str, input: u64) -> Response {
    let mut r = call(id, command);
    r.usage.input_tokens = input;
    r
}

fn said(t: &str) -> Response {
    reply(vec![text(t)], "end_turn")
}

/// An executor whose `bash` prints `bytes` bytes.
fn printing(bytes: usize) -> Arc<FakeExecutor> {
    Arc::new(FakeExecutor::new().on("bash", move |_| Ok(json!({"stdout": "x".repeat(bytes)}))))
}

/// Every `tool_result` follows the message with its `tool_use`.
fn assert_sendable(messages: &[Value]) {
    assert_eq!(messages[0]["role"], "user");
    for (i, m) in messages.iter().enumerate() {
        for b in m["content"].as_array().into_iter().flatten() {
            if b["type"] == "tool_result" {
                let calls = messages[i - 1]["content"].as_array().unwrap();
                assert!(
                    calls
                        .iter()
                        .any(|c| c["type"] == "tool_use" && c["id"] == b["tool_use_id"]),
                    "message {i}: a result without its call"
                );
            }
        }
    }
}

const INSTRUCTIONS: &str = "<project_instructions>\nuse pnpm\n</project_instructions>";

/// H1: a conversation that approaches the end of the window is compacted before the next
/// request: the model summarises the older part, the system prompt and the instruction
/// block do not move, what the user wrote survives word for word, the journal records the
/// compacted state, and a resume replays it without asking a model again.
#[tokio::test]
async fn a_conversation_near_the_window_is_compacted_and_resumes_compacted() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let llm = Arc::new(ScriptedLlm::new(vec![
        call("t1", "make"),
        // The provider counts 5800 prompt tokens for the second request: the result of
        // `make test`, cut to fit the little room left, takes the conversation over.
        call_after("t2", "make test", 5_800),
        // Asked for the summary.
        said("1. Task: build it. 4. Commands: make passed, make test passed."),
        said("All built."),
        said("Yes."),
    ]));
    let exec = Arc::new(FakeExecutor::new().on("bash", |input| {
        let size = if input["command"] == "make" {
            100
        } else {
            6_000
        };
        Ok(json!({"stdout": "x".repeat(size)}))
    }));
    let mut cfg = EngineConfig::new(llm.clone(), exec, "sys", Vec::new());
    cfg.session_id = "s1".into();
    cfg.preamble = vec![INSTRUCTIONS.into()];
    cfg.store = Some(
        SessionStorage::create(
            Arc::new(FileSessionStore::new(dir.path().to_path_buf())),
            SessionHeader::new("s1", "fake-model", "sys", SessionSpec::default()),
        )
        .unwrap(),
    );
    // A window of 10k tokens, 2k of it for the answer: compaction at 80% of 8k = 6.4k.
    cfg.context.window = Some(10_000);
    cfg.context.reserve_output = 2_000;
    cfg.context.compact_at_pct = 80;
    assert_eq!(cfg.context.compact_at(10_000), Some(6_400));
    // Results are cut to 2 KiB in a window this small: with 5% of the threshold (320
    // tokens) kept verbatim, not even the last result is, and all of it is summarised.
    cfg.context.keep_recent_pct = 5;
    let mut r = Rig::start(cfg);

    assert_eq!(
        r.turn("Build it. Never touch vendor/.").await,
        TurnOutcome::Done
    );
    assert_eq!(r.compactions(), [CompactReason::Auto]);
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 4);
    // The request for the summary: the conversation as it was, then the compact prompt.
    // Same system prompt, same leading messages: the provider's cache is hit.
    assert_eq!(reqs[2].len(), 6);
    assert_eq!(reqs[2][..3], reqs[1][..]);
    assert_eq!(reqs[2][5]["content"], COMPACT_PROMPT);
    assert!(llm.systems().iter().all(|s| s == "sys"));
    // The request after it: one message. The instruction block first, byte for byte; then
    // the summary with the user's words.
    assert_eq!(reqs[3].len(), 1);
    let blocks = reqs[3][0]["content"].as_array().unwrap();
    // The turn was in the middle of its work: the request ends with the note to go on.
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[2], text(CONTINUE_NOTE));
    assert_eq!(blocks[0], text(INSTRUCTIONS));
    assert_eq!(blocks[0], reqs[0][0]["content"][0]);
    let summary = blocks[1]["text"].as_str().unwrap();
    assert!(summary.starts_with(SUMMARY_OPEN), "{summary}");
    assert!(
        summary.contains("<user_message>\nBuild it. Never touch vendor/.\n</user_message>"),
        "{summary}"
    );
    assert!(summary.contains("make test passed"), "{summary}");
    assert!(!summary.contains("xxxx"), "tool output is not carried over");
    // The summary was not streamed to the front end as an answer, and it was paid for.
    assert!(
        !r.seen
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TextDelta { text } if text.contains("1. Task")))
    );
    let usages: Vec<(u64, u64)> = r
        .seen
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Usage { context, .. } => Some((context.used, context.window)),
            _ => None,
        })
        .collect();
    assert_eq!(usages.len(), 4);
    assert!(usages.iter().all(|(_, window)| *window == 10_000));
    // The meter: the provider's count of each request plus its answer.
    assert_eq!((usages[0].0, usages[1].0), (120, 5_820));
    let compacted = r
        .seen
        .iter()
        .find_map(|e| match e.kind {
            EventKind::Compacted {
                tokens_before,
                tokens_after,
                messages_before,
                messages_after,
                window,
                ..
            } => Some((
                tokens_before,
                tokens_after,
                messages_before,
                messages_after,
                window,
            )),
            _ => None,
        })
        .unwrap();
    assert!(compacted.0 >= 6_400 && compacted.1 < 1_000, "{compacted:?}");
    assert_eq!((compacted.2, compacted.3, compacted.4), (5, 1, 10_000));

    let history = r.history().await;
    assert_eq!(history.len(), 2);
    assert_sendable(&history);
    r.close().await;

    // The journal holds the compacted conversation, and says it was a compaction.
    let s = store::load(&path).unwrap();
    assert_eq!(s.messages, history);
    assert_eq!(s.totals.requests, 4);
    let records: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let c: Vec<&Value> = records
        .iter()
        .filter(|r| !r["compaction"].is_null())
        .collect();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0]["type"], "step");
    assert_eq!(c[0]["base"], 0);
    assert_eq!(c[0]["compaction"]["reason"], "auto");
    assert_eq!(c[0]["compaction"]["messages_before"], 5);
    assert_eq!(c[0]["messages"].as_array().unwrap().len(), 1);

    // A resume starts from the compacted conversation: no summary is asked for again.
    let llm2 = Arc::new(ScriptedLlm::new(vec![said("Yes.")]));
    let mut cfg = EngineConfig::new(llm2.clone(), printing(10), "sys", Vec::new());
    cfg.history = s.messages.clone();
    cfg.context.window = Some(10_000);
    cfg.context.reserve_output = 2_000;
    let mut r = Rig::start(cfg);
    assert_eq!(r.history().await, history);
    assert_eq!(r.turn("done?").await, TurnOutcome::Done);
    assert!(r.compactions().is_empty());
    let reqs = llm2.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0][..2], history[..]);
    r.close().await;
}

/// H1: a provider that answers "context too long" used to cost the whole turn (it was
/// rolled back as an invalid request, every tool round with it, and the next prompt hit
/// the same wall). Now the conversation is compacted and the request is sent again, once.
#[tokio::test]
async fn a_context_too_long_answer_compacts_and_retries_instead_of_rolling_back() {
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Ok(call("t1", "make")),
        Err(bad_request(TOO_LONG)),
        Ok(said("Built.")),
    ]));
    let exec = printing(2_000);
    let mut r = Rig::start(EngineConfig::new(
        llm.clone(),
        exec.clone(),
        "sys",
        Vec::new(),
    ));
    assert_eq!(r.turn("build it").await, TurnOutcome::Done);
    assert_eq!(r.compactions(), [CompactReason::Overflow]);
    assert!(
        !r.seen
            .iter()
            .any(|e| matches!(e.kind, EventKind::Notice(Notice::RolledBack)))
    );
    // The tool ran once; the request that was refused was sent again, compacted.
    assert_eq!(exec.calls().len(), 1);
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(methods(&r), ["stubbed"]);
    assert_sendable(&reqs[2]);
    assert_eq!(reqs[2][..2], reqs[1][..2]);
    assert!(
        reqs[2][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("[tool result stubbed: bash(make)")
    );
    assert_eq!(r.history().await.len(), 4);
    r.close().await;
}

/// H1: when compacting does not help either, the turn ends with its own outcome, nothing
/// the turn did is removed, and the session can still be used.
#[tokio::test]
async fn a_conversation_that_cannot_be_made_to_fit_ends_the_turn_and_keeps_everything() {
    let mut first = call("t1", "make");
    first
        .content
        .insert(0, text(&"assistant prose ".repeat(2_000)));
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Ok(first),
        Err(bad_request(TOO_LONG)),
        // The request for the summary is too long as well, and so is its smaller form.
        Err(bad_request(TOO_LONG)),
        Err(bad_request(TOO_LONG)),
        // The next prompt: compaction is tried again and works.
        Err(bad_request(TOO_LONG)),
        Ok(said("1. Task: build it.")),
        Ok(said("Here.")),
    ]));
    let exec = printing(2_000);
    let mut r = Rig::start(EngineConfig::new(
        llm.clone(),
        exec.clone(),
        "sys",
        Vec::new(),
    ));
    let outcome = r.turn("build it").await;
    let TurnOutcome::ContextFull(message) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        message.contains("does not fit the model's context window") && message.contains(TOO_LONG),
        "{message}"
    );
    assert!(r.compactions().is_empty());
    assert!(
        !r.seen
            .iter()
            .any(|e| matches!(e.kind, EventKind::Notice(Notice::RolledBack)))
    );
    // The prompt, the call and its result are all still there.
    let history = r.history().await;
    assert_eq!(history.len(), 3);
    assert_sendable(&history);
    assert_eq!(history[2]["content"][0]["tool_use_id"], "t1");
    // The second, smaller request for a summary had its tool results cut short.
    let reqs = llm.requests();
    let full = reqs[2][2]["content"][0]["content"].as_str().unwrap().len();
    let clipped = reqs[3][2]["content"][0]["content"].as_str().unwrap().len();
    assert!(full > 2_000 && clipped < 1_900, "{full} {clipped}");

    assert_eq!(r.turn("and now?").await, TurnOutcome::Done);
    assert_eq!(r.compactions(), [CompactReason::Overflow]);
    assert_eq!(exec.calls().len(), 1);
    r.close().await;
}

/// H1: `Op::Compact` compacts on request, between turns, and the conversation goes on.
/// Most of the old part is the model's own prose, which stubbing cannot shrink: the
/// summary is the step that makes room.
#[tokio::test]
async fn compaction_on_request() {
    let mut first = call("t1", "ls");
    first.content.insert(0, text(&"looking ".repeat(2_000)));
    let llm = Arc::new(ScriptedLlm::new(vec![
        first,
        said("Two files."),
        said("1. Task: list the files. There are two."),
        said("Still two."),
    ]));
    let mut r = Rig::start(EngineConfig::new(
        llm.clone(),
        printing(3_000),
        "sys",
        Vec::new(),
    ));
    assert_eq!(r.turn("what is here?").await, TurnOutcome::Done);
    assert_eq!(r.history().await.len(), 4);
    r.engine.compact().unwrap();
    r.until(|k| matches!(k, EventKind::Compacted { .. })).await;
    assert_eq!(r.compactions(), [CompactReason::Manual]);
    assert_eq!(methods(&r), ["summary"]);
    // Nothing is running: no note that would make the model act without being asked.
    assert!(
        !serde_json::to_string(&r.history().await)
            .unwrap()
            .contains("harness_note")
    );
    // The summary, and the last answer as it was.
    let history = r.history().await;
    assert_eq!(history.len(), 2);
    assert_sendable(&history);
    let summary = history[0]["content"][0]["text"].as_str().unwrap();
    assert!(summary.starts_with(SUMMARY_OPEN), "{summary}");
    assert!(
        summary.contains("<user_message>\nwhat is here?\n</user_message>"),
        "{summary}"
    );
    assert!(summary.contains("There are two."), "{summary}");
    assert_eq!(history[1]["content"], json!([text("Two files.")]));
    assert_eq!(r.turn("sure?").await, TurnOutcome::Done);
    let last = llm.requests().pop().unwrap();
    assert_eq!(last[..2], history[..]);
    assert_eq!(last[2]["content"], "sure?");
    r.close().await;
}

/// `Op::Compact` on a conversation whose bulk is an old tool result: stubbing makes the
/// room, no summary is asked for, and the conversation goes on. The provider counted far
/// fewer tokens (120) than the estimate of the history; the limits of a manual compaction
/// are taken in the same units as the candidates, so that low count does not make the
/// stubbed conversation look too large.
#[tokio::test]
async fn compaction_on_request_stubs_an_old_tool_result_without_a_summary() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        call("t1", "ls"),
        said("Two files."),
        said("Still two."),
    ]));
    let mut r = Rig::start(EngineConfig::new(
        llm.clone(),
        printing(3_000),
        "sys",
        Vec::new(),
    ));
    assert_eq!(r.turn("what is here?").await, TurnOutcome::Done);
    let raw = r.history().await;
    assert_eq!(raw.len(), 4);
    r.engine.compact().unwrap();
    r.until(|k| matches!(k, EventKind::Compacted { .. })).await;
    assert_eq!(r.compactions(), [CompactReason::Manual]);
    assert_eq!(methods(&r), ["stubbed"]);
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    // No request for a summary was made.
    assert_eq!(llm.requests().len(), 2);
    assert!(
        llm.requests()
            .iter()
            .all(|req| req.last().unwrap()["content"] != COMPACT_PROMPT)
    );
    // Every message is still there; only the old result is a stub.
    let history = r.history().await;
    assert_eq!(history.len(), 4);
    assert_sendable(&history);
    assert_eq!(history[..2], raw[..2]);
    assert_eq!(history[3], raw[3]);
    assert_eq!(history[2]["content"][0]["tool_use_id"], "t1");
    assert!(
        history[2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("[tool result stubbed: bash(ls)")
    );
    assert_eq!(r.turn("sure?").await, TurnOutcome::Done);
    let last = llm.requests().pop().unwrap();
    assert_eq!(last[..4], history[..]);
    assert_eq!(last[4]["content"], "sure?");
    r.close().await;
}

/// H1: one tool result cannot fill the window, whichever tool it comes from: past the cap
/// its middle is cut out and a marker says how much and what to do.
#[tokio::test]
async fn a_huge_tool_result_is_cut_with_a_marker() {
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use(
                "t1",
                "mcp__docs__search",
                json!({"q": "everything"}),
            )],
            "tool_use",
        ),
        said("ok"),
    ]));
    let exec = Arc::new(FakeExecutor::new().on("mcp__docs__search", |_| {
        Ok(json!({"text": format!("HEAD{}TAIL", "y".repeat(400_000))}))
    }));
    let mut cfg = EngineConfig::new(llm.clone(), exec, "sys", Vec::new());
    cfg.context.window = Some(200_000);
    // The provider counted 120 tokens for the request and its answer: a twelfth of the
    // room left in the usable window (180k), at 2 bytes a token.
    let cap = cfg.context.result_cap(200_000, 120, 1);
    assert_eq!(cap, 29_980);
    let mut r = Rig::start(cfg);
    assert_eq!(r.turn("search").await, TurnOutcome::Done);
    let result = llm.requests()[1][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(result.len() <= cap, "{}", result.len());
    assert!(result.len() > cap - 1024, "{}", result.len());
    let body: Value = serde_json::from_str(&result).unwrap();
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("HEAD") && text.ends_with("TAIL"));
    assert!(
        text.contains("\n[truncated: ") && text.contains("bytes omitted here by crab"),
        "no marker"
    );
    // An MCP tool's parameters are not known: the generic way to ask for less.
    assert!(text.contains("ask for a smaller piece"), "no hint");
    // The front end sees what the model sees.
    let shown = r
        .seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, .. } => Some(outcome.output.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(shown, body);
    r.close().await;
}

/// The same large output takes less of a fuller conversation: the cap is a share of the
/// room left in the window, not of the whole window. The marker names the tool's own
/// way to ask for less.
#[tokio::test]
async fn a_tool_result_is_cut_tighter_the_fuller_the_context() {
    async fn read_after(input: u64) -> String {
        let mut first = reply(
            vec![tool_use(
                "t1",
                "file_read",
                json!({"path": "/work/big.log"}),
            )],
            "tool_use",
        );
        first.usage.input_tokens = input;
        let llm = Arc::new(ScriptedLlm::new(vec![first, said("ok")]));
        let exec = Arc::new(FakeExecutor::new().on("file_read", |_| {
            let content: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
            Ok(json!({"path": "/work/big.log", "content": content}))
        }));
        let mut cfg = EngineConfig::new(llm.clone(), exec, "sys", Vec::new());
        cfg.context.window = Some(200_000);
        cfg.context.compact_at_pct = 0;
        let mut r = Rig::start(cfg);
        assert_eq!(r.turn("read it").await, TurnOutcome::Done);
        let result = llm.requests()[1][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        r.close().await;
        result
    }
    // 10% and 50% of the window taken (plus the 20 tokens of the answer).
    let early = read_after(20_000).await;
    let late = read_after(100_000).await;
    assert!(
        early.len() <= 26_700 && early.len() > 25_000,
        "{}",
        early.len()
    );
    assert!(
        late.len() <= 13_400 && late.len() > 12_000,
        "{}",
        late.len()
    );
    for result in [&early, &late] {
        let body: Value = serde_json::from_str(result).unwrap();
        let text = body["content"].as_str().unwrap();
        assert!(text.starts_with("line 0\n") && text.ends_with("line 39999\n"));
        assert!(
            text.contains("call file_read again with `offset` and `limit`"),
            "no file_read hint"
        );
    }
}

/// M7: a model that keeps making the same call and getting the same answer used to run to
/// the step limit (100 requests). It is stopped after `loop_limit` identical rounds, with
/// its own outcome, and the session stays usable.
#[tokio::test]
async fn the_same_call_with_the_same_result_over_and_over_is_stopped_as_a_loop() {
    let mut script: Vec<Response> = (0..20)
        .map(|i| call(&format!("t{i}"), "cargo build"))
        .collect();
    script.push(said("Sorry."));
    let llm = Arc::new(ScriptedLlm::new(script));
    let exec = Arc::new(
        FakeExecutor::new().on("bash", |_| Ok(json!({"exit_code": 101, "stderr": "E0308"}))),
    );
    let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
    assert_eq!(cfg.budget.loop_limit, 8, "the default");
    cfg.budget.loop_limit = 4;
    let mut r = Rig::start(cfg);
    let outcome = r.turn("fix the build").await;
    let TurnOutcome::LoopDetected(message) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        message.contains("(bash)") && message.contains("4 times in a row"),
        "{message}"
    );
    assert_eq!(exec.calls().len(), 4);
    assert_eq!(llm.requests().len(), 4);
    // The last round is answered: the conversation can be sent again.
    let history = r.history().await;
    assert_eq!(history.len(), 9);
    assert_sendable(&history);
    assert_eq!(history[8]["content"][0]["tool_use_id"], "t3");
    r.close().await;

    // The same call with a result that changes is work, not a loop.
    let llm = Arc::new(ScriptedLlm::new(
        (0..6)
            .map(|i| call(&format!("t{i}"), "tail build.log"))
            .chain([said("Done.")])
            .collect(),
    ));
    let n = std::sync::atomic::AtomicU32::new(0);
    let exec = Arc::new(FakeExecutor::new().on("bash", move |_| {
        Ok(json!({"stdout": n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)}))
    }));
    let mut cfg = EngineConfig::new(llm, exec, "sys", Vec::new());
    cfg.budget.loop_limit = 4;
    let mut r = Rig::start(cfg);
    assert_eq!(r.turn("watch the build").await, TurnOutcome::Done);
    r.close().await;
}

/// A model whose every request is retried five times and then fails.
struct Flaky;

impl LlmClient for Flaky {
    fn model(&self) -> &str {
        "flaky"
    }
    fn send(&self, _req: &Request<'_>) -> LlmStream {
        LlmStream::spawn(|mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            for attempt in 1..=5 {
                tx.on_event(LlmEvent::Retry {
                    attempt,
                    wait: Duration::ZERO,
                    reason: "HTTP 529 overloaded".into(),
                });
                tokio::task::yield_now().await;
            }
            Err::<Response, _>(LlmError::Stream("gave up".into()))
        })
    }
}

/// M7: one prompt is bounded in tokens, wall time and retries as well as in steps, and
/// the outcome names the cap.
#[tokio::test]
async fn a_prompt_stops_at_its_token_wall_time_and_retry_caps() {
    // Tokens: each response is 120 tokens; the cap is checked before each request.
    let llm = Arc::new(ScriptedLlm::new(
        (0..10)
            .map(|i| call(&format!("t{i}"), &format!("step {i}")))
            .collect(),
    ));
    let mut cfg = EngineConfig::new(llm.clone(), printing(10), "sys", Vec::new());
    cfg.budget.max_tokens = Some(300);
    let mut r = Rig::start(cfg);
    let outcome = r.turn("go").await;
    let TurnOutcome::BudgetExceeded(message) = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        message.starts_with("tokens: this prompt has used 360 tokens (the cap is 300)"),
        "{message}"
    );
    assert_eq!(engine::budget::limit_of(message), Some("tokens"));
    assert_eq!(llm.requests().len(), 3);
    assert_sendable(&r.history().await);
    // The cap is per prompt: the next one has its own.
    assert!(matches!(
        r.turn("go on").await,
        TurnOutcome::BudgetExceeded(_)
    ));
    assert_eq!(llm.requests().len(), 6);
    r.close().await;

    // Wall time.
    let llm = Arc::new(ScriptedLlm::new(vec![said("never asked")]));
    let mut cfg = EngineConfig::new(llm.clone(), printing(10), "sys", Vec::new());
    cfg.budget.max_wall = Some(Duration::ZERO);
    let mut r = Rig::start(cfg);
    let outcome = r.turn("go").await;
    assert!(
        matches!(&outcome, TurnOutcome::BudgetExceeded(m) if m.starts_with("wall_time: ")),
        "{outcome:?}"
    );
    assert!(llm.requests().is_empty());
    r.close().await;

    // Retries: the provider keeps failing. Without a cap the turn ends when the client
    // gives up on the request; with a cap of 3 it ends at the fourth retry.
    let mut cfg = EngineConfig::new(Arc::new(Flaky), printing(10), "sys", Vec::new());
    assert_eq!(cfg.budget.max_retries, 20, "the default");
    cfg.budget.max_retries = 3;
    let mut r = Rig::start(cfg);
    let outcome = r.turn("go").await;
    assert!(
        matches!(&outcome, TurnOutcome::BudgetExceeded(m) if m.starts_with("retries: ")),
        "{outcome:?}"
    );
    let retries = r
        .seen
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Retry { .. }))
        .count();
    assert_eq!(retries, 3);
    assert!(r.errors().iter().any(|e| e.contains("stopped at a limit")));
    r.close().await;
    let mut r = Rig::start(EngineConfig::new(
        Arc::new(Flaky),
        printing(10),
        "sys",
        Vec::new(),
    ));
    assert!(matches!(r.turn("go").await, TurnOutcome::Failed(_)));
    r.close().await;
}

/// Found live: after a compaction in the middle of a turn the model saw a summary and one
/// last tool result, reported on that result and stopped, with most of the task open. The
/// request after such a compaction now ends with the harness's note to continue, after the
/// last tool result; a compaction at the start of a turn carries no such note; and the
/// time a compaction takes is its own timing mark, not harness overhead.
#[tokio::test]
async fn a_mid_turn_compaction_tells_the_model_to_go_on_and_a_turn_boundary_one_does_not() {
    let mut first = call("t1", "cat file01.txt");
    first.content.insert(0, text(&"working ".repeat(1_100)));
    let mut last = said(&format!("All twelve read. {}", "details ".repeat(550)));
    // The provider's count after the first turn is past the threshold again.
    last.usage.input_tokens = 7_000;
    let llm = Arc::new(ScriptedLlm::new(vec![
        first,
        call_after("t2", "cat file02.txt", 3_000),
        call_after("t3", "cat file03.txt", 5_800),
        said("6. Done so far: file01, file02. Remaining: file03 to file12. Next step: file03."),
        call("t4", "cat file04.txt"),
        last,
        said("6. Done so far: all twelve files. Remaining: nothing. Next step: none."),
        said("You are welcome."),
    ]));
    let exec = printing(3_000);
    let mut cfg = EngineConfig::new(llm.clone(), exec.clone(), "sys", Vec::new());
    cfg.context.window = Some(10_000);
    cfg.context.reserve_output = 2_000;
    // Compaction at 80% of 8k = 6.4k, which the provider's counts below are set around.
    cfg.context.compact_at_pct = 80;
    // Results are cut to 2 KiB in a window this small: 15% of the threshold (960 tokens)
    // keeps one round verbatim, not two.
    cfg.context.keep_recent_pct = 15;
    let mut r = Rig::start(cfg);

    assert_eq!(
        r.turn("Read file01.txt to file12.txt, one per step.").await,
        TurnOutcome::Done
    );
    assert_eq!(r.compactions(), [CompactReason::Auto]);
    // The model went on with the work after the compaction.
    assert_eq!(exec.calls().len(), 4);
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[3].last().unwrap()["content"], COMPACT_PROMPT);
    // The request after the compaction: the summary, the last round as it was, and after
    // its tool result the note. Nothing follows the note.
    let after = &reqs[4];
    assert_sendable(after);
    assert_eq!(after.len(), 3);
    assert!(
        after[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Next step: file03.")
    );
    assert_eq!(after[1]["content"][0]["id"], "t3");
    let tail = after[2]["content"].as_array().unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0]["tool_use_id"], "t3");
    assert_eq!(tail[1], text(CONTINUE_NOTE));

    // The compaction's time is in its own mark, on the step it preceded.
    let timings = r
        .seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { timings, .. } => Some(timings.clone()),
            _ => None,
        })
        .unwrap();
    let marks: Vec<bool> = timings.steps.iter().map(|s| s.compaction_us > 0).collect();
    assert_eq!(marks, [false, false, false, true, false]);
    let s = &timings.steps[3];
    assert!(
        s.overhead_us() + s.compaction_us + s.model_us() + s.tools_us() <= s.end_us - s.start_us
    );
    assert_eq!(timings.compaction_us(), s.compaction_us);

    // The next prompt arrives with the conversation over the threshold: it is compacted
    // before the first request of the turn. The user speaks last; no note.
    assert_eq!(r.turn("thanks").await, TurnOutcome::Done);
    assert_eq!(r.compactions(), [CompactReason::Auto, CompactReason::Auto]);
    let reqs = llm.requests();
    let after = reqs.last().unwrap();
    assert_sendable(after);
    assert!(
        !serde_json::to_string(after)
            .unwrap()
            .contains("harness_note"),
        "{after:?}"
    );
    let last = after.last().unwrap();
    assert_eq!(last["role"], "user");
    let said_last = match &last["content"] {
        Value::String(s) => s.clone(),
        blocks => blocks.as_array().unwrap().last().unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned(),
    };
    assert_eq!(said_last, "thanks");
    // The note of the first compaction was never taken for words of the user.
    let summary = after[0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(summary.matches("<user_message>").count(), 1, "{summary}");
    r.close().await;
}

#[derive(Debug, PartialEq, serde::Serialize)]
struct RecordedRequest {
    system: String,
    tools: Vec<Value>,
    messages: Vec<Value>,
}

struct CompactionModel {
    summary: Option<String>,
    requests: std::sync::Mutex<Vec<RecordedRequest>>,
}

impl CompactionModel {
    fn new(summary: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            summary,
            requests: Default::default(),
        })
    }
}

impl LlmClient for CompactionModel {
    fn model(&self) -> &str {
        "fake-model"
    }

    fn send(&self, req: &Request<'_>) -> LlmStream {
        let mut requests = self.requests.lock().unwrap();
        requests.push(RecordedRequest {
            system: req.system.into(),
            tools: req.tools.into(),
            messages: req.messages.into(),
        });
        let tail = &req.messages.last().unwrap()["content"];
        let mut response = if tail == COMPACT_PROMPT {
            self.summary
                .as_deref()
                .map(said)
                .ok_or_else(|| bad_request("summary unavailable"))
        } else if tail.as_str().is_some_and(|s| s.starts_with("read ")) {
            Ok(call(&format!("read-{}", requests.len()), "cat example"))
        } else {
            Ok(said("done"))
        };
        if let Ok(response) = &mut response {
            response.usage = Default::default();
        }
        LlmStream::spawn(|_tx| async move { response })
    }
}

fn compaction_config(model: Arc<CompactionModel>) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        model,
        printing(7_000),
        "system prompt",
        vec![
            json!({"name": "bash", "description": "Run a command", "input_schema": {"type": "object"}}),
        ],
    );
    cfg.context.window = Some(50_000);
    cfg.context.reserve_output = 5_000;
    cfg.context.compact_at_pct = 40;
    cfg
}

fn methods(r: &Rig) -> Vec<String> {
    r.seen
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Compacted { .. }))
        .map(|e| {
            serde_json::to_value(&e.kind).unwrap()["method"]
                .as_str()
                .unwrap_or("missing")
                .to_owned()
        })
        .collect()
}

fn is_summary(req: &RecordedRequest) -> bool {
    req.messages.last().unwrap()["content"] == COMPACT_PROMPT
}

#[tokio::test]
async fn requests_between_compaction_triggers_share_an_identical_prefix() {
    let model = CompactionModel::new(None);
    let mut r = Rig::start(compaction_config(model.clone()));
    for i in 0..21 {
        assert_eq!(r.turn(&format!("read {i}")).await, TurnOutcome::Done);
    }
    assert_eq!(methods(&r), ["stubbed", "stubbed"]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 42);
    let mut rewritten = 0;
    for pair in requests.windows(2) {
        let [prev, next] = pair else { unreachable!() };
        assert_eq!(prev.system.as_bytes(), next.system.as_bytes());
        assert_eq!(
            serde_json::to_vec(&prev.tools).unwrap(),
            serde_json::to_vec(&next.tools).unwrap()
        );
        assert!(prev.messages.len() < next.messages.len());
        let prefix = &next.messages[..prev.messages.len()];
        if serde_json::to_vec(&prev.messages).unwrap() != serde_json::to_vec(prefix).unwrap() {
            rewritten += 1;
            assert!(
                serde_json::to_string(prefix)
                    .unwrap()
                    .contains("[tool result stubbed:")
            );
        }
    }
    assert_eq!(rewritten, 2);
}

#[tokio::test]
async fn a_long_session_survives_when_every_summary_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "stubbed");
    let model = CompactionModel::new(None);
    let mut cfg = compaction_config(model.clone());
    cfg.session_id = "stubbed".into();
    cfg.store = Some(
        SessionStorage::create(
            Arc::new(FileSessionStore::new(dir.path().to_path_buf())),
            SessionHeader::new(
                "stubbed",
                "fake-model",
                "system prompt",
                SessionSpec::default(),
            ),
        )
        .unwrap(),
    );
    let mut r = Rig::start(cfg);
    for i in 0..12 {
        assert_eq!(r.turn(&format!("read {i}")).await, TurnOutcome::Done);
    }
    for i in 0..14 {
        assert_eq!(
            r.turn(&format!("prose {i} {}", "p".repeat(7_000))).await,
            TurnOutcome::Done
        );
    }
    let methods = methods(&r);
    assert_eq!(methods[0], "stubbed");
    assert!(
        methods.iter().any(|method| method == "dropped"),
        "{methods:?}"
    );
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    {
        let requests = model.requests.lock().unwrap();
        assert!(requests.iter().any(is_summary));
        for req in requests.iter() {
            assert_sendable(&req.messages);
        }
    }
    let history = r.history().await;
    r.close().await;
    assert_eq!(store::load(&path).unwrap().messages, history);
    let journal = std::fs::read_to_string(&path).unwrap();
    assert!(journal.contains(&"x".repeat(6_000)));
    assert!(journal.contains("[tool result stubbed:"));
}

#[tokio::test]
async fn dropping_rounds_happens_only_when_stubbing_and_summary_are_not_enough() {
    // `prose`: how many times each prompt repeats "prose " (0: a short prompt). With 1_500
    // the stubbed conversation is still over the threshold; with 700 it fits under the
    // threshold but not under the post-compaction target, so a summary is asked for.
    for (prose, summary, expected, summary_calls) in [
        (0, None, "stubbed", 0),
        (1_500, Some("summary".into()), "summary", 1),
        (1_500, None, "dropped", 1),
        (1_500, Some("oversized ".repeat(12_000)), "dropped", 1),
        (700, Some("oversized ".repeat(12_000)), "stubbed", 1),
    ] {
        let model = CompactionModel::new(summary);
        let mut cfg = compaction_config(model.clone());
        for i in 0..8 {
            let id = format!("t{i}");
            let prompt = if prose > 0 {
                "prose ".repeat(prose)
            } else {
                "read".into()
            };
            cfg.history.extend([
                json!({"role":"user","content":prompt}),
                json!({"role":"assistant","content":[tool_use(&id, "bash", json!({"command":"ls"}))]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"x".repeat(7_500)}]}),
                json!({"role":"assistant","content":[text("done")]}),
            ]);
        }
        let mut r = Rig::start(cfg);
        assert_eq!(r.turn("finish").await, TurnOutcome::Done);
        assert_eq!(methods(&r), [expected]);
        let history = r.history().await;
        assert_sendable(&history);
        if expected == "stubbed" && prose > 0 {
            // Stubbing keeps every prompt verbatim.
            let kept = "prose ".repeat(prose);
            assert_eq!(history.iter().filter(|m| m["content"] == kept).count(), 8);
        }
        let requests = model.requests.lock().unwrap();
        assert_eq!(
            requests.iter().filter(|r| is_summary(r)).count(),
            summary_calls
        );
    }
}

#[tokio::test]
async fn summary_request_uses_unmodified_pre_stub_history() {
    let model = CompactionModel::new(Some("summary".into()));
    let mut cfg = compaction_config(model.clone());
    cfg.context.compact_at_pct = 0;
    let mut r = Rig::start(cfg);
    for i in 0..4 {
        assert_eq!(
            r.turn(&format!("read {i} {}", "p".repeat(15_000))).await,
            TurnOutcome::Done
        );
    }
    let raw = r.history().await;
    r.engine.compact().unwrap();
    r.until(|k| matches!(k, EventKind::Compacted { .. })).await;
    let requests = model.requests.lock().unwrap();
    let prior = &requests[requests.len() - 2];
    let summary = requests.last().unwrap();
    assert!(is_summary(summary));
    let prefix = &summary.messages[..summary.messages.len() - 1];
    assert_eq!(
        serde_json::to_vec(prefix).unwrap(),
        serde_json::to_vec(&raw[..prefix.len()]).unwrap()
    );
    assert!(prior.messages.starts_with(prefix));
    assert!(
        serde_json::to_string(prefix)
            .unwrap()
            .contains(&"x".repeat(1_500))
    );
    assert_eq!(prior.system, summary.system);
    assert_eq!(
        serde_json::to_vec(&prior.tools).unwrap(),
        serde_json::to_vec(&summary.tools).unwrap()
    );
}

#[tokio::test]
async fn host_compaction_keeps_history_and_returns_both_window_errors() {
    let mut cut = said("partial");
    cut.stop_reason = Some("model_context_window_exceeded".into());
    for result in [Ok(cut), Err(bad_request(TOO_LONG))] {
        let provider_error = result.is_err();
        let llm = Arc::new(ScriptedLlm::with_results(vec![result]));
        let mut cfg = EngineConfig::new(llm.clone(), printing(2000), "sys", vec![]);
        let cap = cfg.context.result_cap(32000, 2000, 2);
        cfg.context.compaction_disabled = true;
        assert_eq!(cfg.context.result_cap(32000, 2000, 2), cap);
        assert_eq!(cfg.context.compact_at(32000), None);
        let mut r = Rig::start(cfg);
        let TurnOutcome::ContextFull(message) = r.turn("hello").await else {
            panic!("the turn ends with ContextFull");
        };
        // The front ends that ignore `ContextFull` rely on the error event to say it.
        assert_eq!(r.errors(), std::slice::from_ref(&message));
        assert!(
            message.contains("compaction is owned by the host"),
            "{message}"
        );
        assert_eq!(message.contains(TOO_LONG), provider_error, "{message}");
        let history = r.history().await;
        r.engine.compact().unwrap();
        let owned = "compaction is owned by the host";
        r.until(|k| matches!(k, EventKind::Error { message } if message == owned))
            .await;
        assert_eq!(r.history().await, history);
        assert!(r.compactions().is_empty());
        assert_eq!(llm.requests().len(), 1);
        r.close().await;
    }
}

/// A cut answer with a tool call, when compaction is owned by the host: the call is
/// answered as not run before the turn ends, so the next prompt can still be sent.
#[tokio::test]
async fn host_compaction_answers_the_calls_of_a_cut_answer() {
    let mut cut = call("t1", "ls");
    cut.stop_reason = Some("model_context_window_exceeded".into());
    let llm = Arc::new(ScriptedLlm::new(vec![cut, said("ok")]));
    let mut cfg = EngineConfig::new(llm.clone(), printing(10), "sys", vec![]);
    cfg.context.compaction_disabled = true;
    let mut r = Rig::start(cfg);
    assert!(matches!(r.turn("hello").await, TurnOutcome::ContextFull(_)));
    assert_eq!(r.errors().len(), 1, "{:?}", r.errors());
    let history = r.history().await;
    assert_sendable(&history);
    let answered = history.last().unwrap()["content"].as_array().unwrap();
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["type"], "tool_result");
    assert_eq!(answered[0]["tool_use_id"], "t1");

    assert_eq!(r.turn("again").await, TurnOutcome::Done);
    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    let sent = &requests[1];
    assert_sendable(sent);
    assert!(
        sent.iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "t1"),
        "{sent:?}"
    );
    assert_eq!(sent.last().unwrap()["content"], "again");
    assert!(r.compactions().is_empty());
    r.close().await;
}

const AVAILABLE: &str =
    "<available_skills>\nhead\n- deploy (/s/deploy/SKILL.md): ship\n</available_skills>";
const UPDATED: &str =
    "<skills_updated>\nThe skills changed.\n- lint (/s/lint/SKILL.md): tidy\n</skills_updated>";
const CLEARED: &str = "<skills_updated>\nNo skills are available any more. Ignore the earlier skill index.\n</skills_updated>";

/// The blocks a compacted conversation starts with, and the user's words in its summary.
async fn compacted_head(
    preamble: &[&str],
    notes: &[&str],
    history: Vec<Value>,
) -> (Vec<Value>, String) {
    let mut first = call("t1", "ls");
    first.content.insert(0, text(&"looking ".repeat(2_000)));
    let llm = Arc::new(ScriptedLlm::new(vec![
        first,
        said("Two files."),
        said("1. Task: list the files."),
    ]));
    let mut cfg = EngineConfig::new(llm.clone(), printing(3_000), "sys", Vec::new());
    cfg.preamble = preamble.iter().map(|s| (*s).to_owned()).collect();
    cfg.prompt_notes = notes.iter().map(|s| (*s).to_owned()).collect();
    cfg.history = history;
    let mut r = Rig::start(cfg);
    assert_eq!(r.turn("what is here?").await, TurnOutcome::Done);
    r.engine.compact().unwrap();
    r.until(|k| matches!(k, EventKind::Compacted { .. })).await;
    let history = r.history().await;
    assert_sendable(&history);
    r.close().await;
    let blocks = history[0]["content"].as_array().unwrap().clone();
    let summary = blocks
        .iter()
        .filter_map(|b| b["text"].as_str())
        .find(|t| t.starts_with(SUMMARY_OPEN))
        .unwrap()
        .to_owned();
    (blocks, summary)
}

/// Sandcrab#38: the skill index is a block of the first message. A compaction keeps it
/// there, next to the instruction block and in front of the summary, and neither it nor
/// an update is taken for something the user wrote.
#[tokio::test]
async fn the_skill_index_survives_compaction_in_the_first_message() {
    let (blocks, summary) = compacted_head(&[INSTRUCTIONS, AVAILABLE], &[], Vec::new()).await;
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert_eq!(blocks[0], text(INSTRUCTIONS));
    assert_eq!(blocks[1], text(AVAILABLE));
    assert!(summary.contains("<user_message>\nwhat is here?\n</user_message>"));
    assert!(!summary.contains("available_skills") && !summary.contains("deploy"));
}

/// A resumed conversation that was told its skills changed: after a compaction only the
/// newest index is left, and a cleared one is dropped.
#[tokio::test]
async fn a_skills_update_replaces_the_older_index_across_compaction_and_a_clear_drops_it() {
    let old = vec![
        json!({"role": "user", "content": [text(INSTRUCTIONS), text(AVAILABLE), text("first")]}),
        json!({"role": "assistant", "content": [text("done")]}),
    ];
    let (blocks, summary) = compacted_head(&[], &[UPDATED], old.clone()).await;
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert_eq!(blocks[0], text(INSTRUCTIONS));
    assert_eq!(blocks[1], text(UPDATED));
    assert!(
        !serde_json::to_string(&blocks)
            .unwrap()
            .contains("(/s/deploy")
    );
    assert!(summary.contains("<user_message>\nfirst\n</user_message>"));
    assert!(!summary.contains("skills_updated") && !summary.contains("lint"));

    let (blocks, summary) = compacted_head(&[], &[CLEARED], old).await;
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(blocks[0], text(INSTRUCTIONS));
    assert!(
        blocks[1]["text"]
            .as_str()
            .unwrap()
            .starts_with(SUMMARY_OPEN)
    );
    assert!(!summary.contains("deploy") && !summary.contains("No skills"));
}

/// Reading a skill is a `file_read`: a small SKILL.md arrives whole, a large one is cut to
/// the room the context has left, with the words that say how to read the rest.
#[tokio::test]
async fn a_skill_read_through_file_read_is_whole_when_small_and_paged_when_large() {
    async fn read(body: String) -> String {
        let llm = Arc::new(ScriptedLlm::new(vec![
            reply(
                vec![tool_use(
                    "t1",
                    "file_read",
                    json!({"path": "/s/deploy/SKILL.md"}),
                )],
                "tool_use",
            ),
            said("ok"),
        ]));
        let exec = Arc::new(FakeExecutor::new().on("file_read", move |_| {
            Ok(json!({"path": "/s/deploy/SKILL.md", "content": body.clone()}))
        }));
        let mut cfg = EngineConfig::new(llm.clone(), exec, "sys", Vec::new());
        cfg.context.window = Some(200_000);
        cfg.preamble = vec![AVAILABLE.into()];
        let mut r = Rig::start(cfg);
        assert_eq!(r.turn("deploy").await, TurnOutcome::Done);
        let out = llm.requests()[1][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        r.close().await;
        out
    }
    let small = "# Deploy\nRun `make ship`.\n".to_owned();
    let out = read(small.clone()).await;
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["content"], small);

    let large: String = (0..40_000).map(|i| format!("step {i}\n")).collect();
    let out = read(large.clone()).await;
    assert!(out.len() < large.len() / 4, "{}", out.len());
    let body: Value = serde_json::from_str(&out).unwrap();
    let text = body["content"].as_str().unwrap();
    assert!(text.starts_with("step 0\n"));
    assert!(text.contains("call file_read again with `offset` and `limit`"));
}
