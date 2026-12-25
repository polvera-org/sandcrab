//! The session store and resume. First the engine on a scripted fake model and a fake tool
//! executor (what is written, what a crash leaves, what a resumed session sends), then the
//! `crab` session on core's fake backend (mounts stored with the session, project
//! instruction files). No network, no API key, no sandbox.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sandcrab_agent::cli::HostMount;
use sandcrab_agent::engine::exec::fake::FakeExecutor;
use sandcrab_agent::engine::history::count_images;
use sandcrab_agent::engine::{
    self, EngineConfig, EngineHandle, Event, EventKind, Events, SessionStorage,
};
use sandcrab_agent::engine::{Notice, TurnOutcome};
use sandcrab_agent::instructions::MAX_FILE_BYTES;
use sandcrab_agent::interrupt::Interrupt;
use sandcrab_agent::llm::anthropic::{AnthropicClient, AnthropicConfig};
use sandcrab_agent::llm::fake::{ScriptedLlm, bad_request, reply, text, tool_use};
use sandcrab_agent::llm::{Request, Response};
use sandcrab_agent::ports::store::{FileSessionStore, MemorySessionStore, SessionStore};
use sandcrab_agent::session::{
    RESUME_NOTE, ResumeTarget, SessionOptions, SessionReport, run_session,
};
use sandcrab_agent::store::{self, LoadedSession, MountSource, SessionHeader, SessionSpec};
use sandcrab_core::testing::FakeBackend;
use sandcrab_sdk::{MountMode, Sandcrab, WorkspaceRef};
use serde_json::{Value, json};

const DEADLINE: Duration = Duration::from_secs(20);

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

    /// Run one turn; returns its number and outcome.
    async fn turn(&mut self, prompt: &str) -> (u64, TurnOutcome) {
        self.engine.prompt(prompt).unwrap();
        let ev = self
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await;
        match ev.kind {
            EventKind::TurnFinished { turn, outcome, .. } => (turn, outcome),
            _ => unreachable!(),
        }
    }

    async fn history(&self) -> Vec<Value> {
        tokio::time::timeout(DEADLINE, self.engine.history())
            .await
            .expect("history before the deadline")
            .unwrap()
    }

    async fn close(mut self) -> Vec<Event> {
        self.engine.close().unwrap();
        self.until(|k| matches!(k, EventKind::Closed { .. })).await;
        self.seen
    }
}

fn thinking(t: &str, signature: &str) -> Value {
    json!({"type": "thinking", "thinking": t, "signature": signature})
}

fn header(id: &str) -> SessionHeader {
    SessionHeader::new(id, "fake-model", "sys", SessionSpec::default())
}

/// The file-backed store rooted where `journal` lives.
fn file_store(journal: &Path) -> Arc<dyn SessionStore> {
    Arc::new(FileSessionStore::new(
        journal
            .parent()
            .expect("a journal under a directory")
            .to_path_buf(),
    ))
}

/// A new session's storage in the store under `path`'s directory.
fn storage(path: &Path, id: &str) -> SessionStorage {
    SessionStorage::create(file_store(path), header(id)).unwrap()
}

/// An executor whose `download` returns a 1x1 PNG (the engine attaches it as an image).
fn executor() -> Arc<FakeExecutor> {
    use base64::Engine as _;
    let png = sandcrab_agent::media::fixtures::png(1, 1);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    Arc::new(FakeExecutor::new().on("download", move |input| {
        Ok(json!({
            "path": input["path"],
            "content_base64": b64,
            "size": png.len(),
            "mode": 420,
        }))
    }))
}

#[tokio::test]
async fn catalog_download_returns_an_image_under_the_model_call_id() {
    let model = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![tool_use(
                "search",
                "tool_search",
                json!({"query":"download"}),
            )],
            "tool_use",
        ),
        reply(
            vec![tool_use(
                "image",
                "tool_call",
                json!({"name":"download","arguments":{"path":"shot.png"}}),
            )],
            "tool_use",
        ),
        reply(vec![text("One pixel.")], "end_turn"),
        reply(vec![text("Yes.")], "end_turn"),
    ]));
    let defs = sandcrab_agent::tools::anthropic_tools(&sandcrab_sdk::tool_definitions());
    let (catalog, tools) = sandcrab_agent::catalog::ToolCatalog::build(defs, &Default::default());
    let mut cfg = EngineConfig::new(model.clone(), executor(), "sys", tools);
    cfg.deferred = Some(Arc::new(catalog));
    let mut rig = Rig::start(cfg);
    assert_eq!(rig.turn("Inspect shot.png").await.1, TurnOutcome::Done);
    let history = rig.history().await;
    let result = &history[4]["content"][0];
    assert_eq!(result["tool_use_id"], "image");
    assert_eq!(result["content"][1]["type"], "image");
    assert!(
        !result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("content_base64")
    );
    rig.engine.compact().unwrap();
    rig.until(|k| matches!(k, EventKind::Compacted { .. }))
        .await;
    assert!(rig.history().await.iter().any(|m| {
        m.to_string()
            .contains("call tool_search again to reload schemas")
    }));
    assert_eq!(rig.turn("sure?").await.1, TurnOutcome::Done);
    assert!(model.systems().windows(2).all(|pair| pair[0] == pair[1]));
    assert!(
        model
            .request_tools
            .lock()
            .unwrap()
            .windows(2)
            .all(|pair| serde_json::to_vec(&pair[0]).unwrap()
                == serde_json::to_vec(&pair[1]).unwrap())
    );
    rig.close().await;
}

/// A new session writing to `path`.
fn new_session(path: &Path, id: &str, script: Vec<Response>) -> (Rig, Arc<ScriptedLlm>) {
    let llm = Arc::new(ScriptedLlm::new(script));
    let mut cfg = EngineConfig::new(llm.clone(), executor(), "sys", Vec::new());
    cfg.session_id = id.to_owned();
    cfg.store = Some(storage(path, id));
    (Rig::start(cfg), llm)
}

/// What `--resume` does with a loaded journal: history, usage, turn counter, id, journal.
fn resumed_session(
    loaded: &LoadedSession,
    script: Vec<Result<Response, sandcrab_agent::llm::LlmError>>,
) -> (Rig, Arc<ScriptedLlm>) {
    let llm = Arc::new(ScriptedLlm::with_results(script));
    let mut cfg = EngineConfig::new(llm.clone(), executor(), "sys", Vec::new());
    cfg.session_id.clone_from(&loaded.header.id);
    cfg.history.clone_from(&loaded.messages);
    cfg.usage = loaded.totals.clone();
    cfg.turns = loaded.turns;
    cfg.store = Some(SessionStorage::resume_loaded(file_store(&loaded.path), loaded).unwrap());
    cfg.prompt_notes = vec![RESUME_NOTE.to_owned()];
    (Rig::start(cfg), llm)
}

fn records(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn types(records: &[Value]) -> Vec<&str> {
    records
        .iter()
        .map(|r| r["type"].as_str().unwrap())
        .collect()
}

/// A first turn with thinking, a tool call and an image; a second, plain one.
fn two_turns() -> Vec<Response> {
    vec![
        reply(
            vec![
                thinking("Look at the screenshot first.", "c2lnLTE="),
                text("Looking."),
                tool_use("t1", "download", json!({"path": "shot.png"})),
                tool_use("t2", "bash", json!({"command": "ls"})),
            ],
            "tool_use",
        ),
        reply(
            vec![
                json!({"type": "redacted_thinking", "data": "b3BhcXVl"}),
                text("It is a 1x1 image."),
            ],
            "end_turn",
        ),
        reply(
            vec![thinking("Nothing to do.", "c2lnLTI="), text("Yes.")],
            "end_turn",
        ),
    ]
}

#[tokio::test]
async fn the_journal_holds_the_exact_messages_and_replays_to_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(&store::sessions_dir(dir.path()), "s1");
    let (mut r, llm) = new_session(&path, "s1", two_turns());
    assert!(!path.exists(), "nothing is written before the first answer");

    assert_eq!(r.turn("what is in shot.png?").await, (1, TurnOutcome::Done));
    // The turn is on disk by the time `TurnFinished` is delivered.
    let after_one = store::load(&path).unwrap();
    assert_eq!(after_one.messages, r.history().await);
    assert_eq!(after_one.turns, 1);

    assert_eq!(r.turn("sure?").await, (2, TurnOutcome::Done));
    let history = r.history().await;
    r.close().await;

    let s = store::load(&path).unwrap();
    assert_eq!(s.messages, history);
    assert_eq!(
        serde_json::to_vec(&s.messages).unwrap(),
        serde_json::to_vec(&history).unwrap()
    );
    assert!(!s.truncated);
    assert_eq!(s.header.id, "s1");
    assert_eq!((s.turns, s.totals.requests), (2, 3));
    assert_eq!(s.totals.total().input_tokens, 300);
    assert_eq!(s.model, "fake-model");

    // Thinking blocks are stored as produced, signatures included; so is the image.
    assert_eq!(
        s.messages[1]["content"][0],
        thinking("Look at the screenshot first.", "c2lnLTE=")
    );
    assert_eq!(
        s.messages[3]["content"][0],
        json!({"type": "redacted_thinking", "data": "b3BhcXVl"})
    );
    assert_eq!(count_images(&s.messages), 1);
    assert_eq!(s.messages, {
        let mut h = llm.requests()[2].clone();
        h.push(json!({"role": "assistant", "content": [
            thinking("Nothing to do.", "c2lnLTI="), text("Yes."),
        ]}));
        h
    });

    // On disk: a header; per turn a record for every assistant message and every round of
    // tool results as they completed, then the turn's own record; the end. Each record
    // adds to what is there.
    let recs = records(&path);
    assert_eq!(
        types(&recs),
        [
            "session", "step", "step", "step", "turn", "step", "turn", "end"
        ]
    );
    assert_eq!(recs[0]["v"], 2);
    let shape = |i: usize| {
        (
            recs[i]["turn"].as_u64().unwrap(),
            recs[i]["base"].as_u64().unwrap(),
            recs[i]["messages"].as_array().unwrap().len(),
        )
    };
    // Turn 1: the prompt with the first answer, the tool results, the second answer.
    assert_eq!(
        [shape(1), shape(2), shape(3)],
        [(1, 0, 2), (1, 2, 1), (1, 3, 1)]
    );
    assert_eq!(
        (&recs[1]["step"], &recs[2]["step"], &recs[3]["step"]),
        (&json!(1), &json!(1), &json!(2))
    );
    assert_eq!(recs[2]["messages"][0]["content"][0]["type"], "tool_result");
    // The steps wrote everything: the turn record closes the turn and adds no message.
    assert_eq!(shape(4), (1, 4, 0));
    assert_eq!(shape(5), (2, 4, 2));
    assert_eq!(shape(6), (2, 6, 0));
    assert_eq!(recs[6]["outcome"], json!({"type": "done"}));
    assert_eq!(recs[6]["usage"]["input_tokens"], 100);
    for i in [5, 6] {
        assert_eq!(
            recs[i]["totals"]["by_model"]["fake-model"]["input_tokens"],
            300
        );
    }
    assert_eq!(recs[4]["timings"]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(recs[7]["turns"], 2);
    for r in &recs {
        let ts = r["ts"].as_str().unwrap();
        assert!(ts.ends_with('Z') && ts.len() == 24, "{ts}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }
}

#[tokio::test]
async fn a_journal_cut_by_a_crash_loads_and_the_session_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let (mut r, _llm) = new_session(&path, "s1", two_turns());
    r.turn("what is in shot.png?").await;
    let after_one = r.history().await;
    let good = std::fs::metadata(&path).unwrap().len() as usize;
    r.turn("sure?").await;
    let after_two = r.history().await;
    // The process dies here: no close, no `end` record, and the last write is cut short.
    let whole = std::fs::read(&path).unwrap();
    drop(r);
    assert!(whole.len() > good + 100);
    // Turn 2 is two records: the step with the prompt and the answer, then the turn.
    let step_end = good + whole[good..].iter().position(|b| *b == b'\n').unwrap() + 1;
    assert!(step_end < whole.len() - 1);

    let crashed = store::journal_path(dir.path(), "crashed");
    // Cut inside the step: the state before the turn.
    for cut in [good + 1, (good + step_end) / 2, step_end - 1] {
        std::fs::write(&crashed, &whole[..cut]).unwrap();
        let s = store::load(&crashed).unwrap();
        assert!(s.truncated, "cut at {cut}");
        assert_eq!(s.valid_len, good as u64);
        assert_eq!(s.messages, after_one, "cut at {cut}");
        assert_eq!((s.turns, s.totals.requests, s.cut_turn), (1, 2, None));
    }
    // Cut inside the turn record: the step is whole, so the turn's messages are there.
    for cut in [step_end + 1, whole.len() - 1] {
        std::fs::write(&crashed, &whole[..cut]).unwrap();
        let s = store::load(&crashed).unwrap();
        assert!(s.truncated, "cut at {cut}");
        assert_eq!(s.valid_len, step_end as u64);
        assert_eq!(s.messages, after_two, "cut at {cut}");
        assert_eq!((s.turns, s.totals.requests, s.cut_turn), (2, 3, Some(2)));
    }

    // Resume from the journal cut inside the step: the torn record is removed, the next
    // turn is turn 2.
    std::fs::write(&crashed, &whole[..good + 1]).unwrap();
    let s = store::load(&crashed).unwrap();
    let (mut r, llm) = resumed_session(&s, vec![Ok(reply(vec![text("Back.")], "end_turn"))]);
    assert_eq!(r.turn("again").await, (2, TurnOutcome::Done));
    assert_eq!(llm.requests()[0][..after_one.len()], after_one[..]);
    let history = r.history().await;
    r.close().await;
    let s = store::load(&crashed).unwrap();
    assert!(!s.truncated);
    assert_eq!(s.messages, history);
    assert_eq!((s.turns, s.totals.requests), (2, 3));
    assert_eq!(
        types(&records(&crashed)),
        [
            "session", "step", "step", "step", "turn", "step", "turn", "end"
        ]
    );
}

/// M2: a process that dies in the middle of a turn loses none of the steps that finished.
/// The journal as a kill leaves it holds every assistant message and every completed round
/// of tool results; the round that was running is answered as interrupted on resume.
#[tokio::test]
async fn a_process_killed_mid_turn_resumes_with_the_steps_that_finished() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                text("Building first."),
                tool_use("t1", "bash", json!({"command": "make"})),
            ],
            "tool_use",
        ),
        reply(
            vec![tool_use("t2", "deploy", json!({"target": "staging"}))],
            "tool_use",
        ),
    ]));
    // The second round's call never returns: the process is "killed" while it runs.
    let exec = Arc::new(FakeExecutor::new().slow("deploy", Duration::from_secs(3600)));
    let mut cfg = EngineConfig::new(llm, exec, "sys", Vec::new());
    cfg.session_id = "s1".into();
    cfg.cancel_wait = Duration::from_millis(50);
    cfg.store = Some(storage(&path, "s1"));
    let mut r = Rig::start(cfg);
    r.engine.prompt("build and deploy").unwrap();
    r.until(|k| matches!(k, EventKind::ToolCallStarted { id, .. } if id == "t2"))
        .await;

    // What SIGKILL leaves is the file as it is at this moment: no turn record, no end.
    let killed = store::journal_path(dir.path(), "killed");
    std::fs::copy(&path, &killed).unwrap();
    assert_eq!(
        types(&records(&killed)),
        ["session", "step", "step", "step"]
    );
    let s = store::load(&killed).unwrap();
    assert!(!s.truncated);
    assert_eq!((s.turns, s.cut_turn, s.totals.requests), (1, Some(1), 2));
    // The prompt, the first answer, its tool results, the second answer.
    assert_eq!(s.messages.len(), 4);
    assert_eq!(s.messages[0]["content"], "build and deploy");
    assert_eq!(s.messages[2]["content"][0]["tool_use_id"], "t1");
    assert_eq!(s.messages[3]["content"][0]["id"], "t2");

    // A new process resumes: the open call is answered as interrupted, nothing is run
    // again, and the conversation can be sent.
    let (mut r2, llm2) = resumed_session(&s, vec![Ok(reply(vec![text("Checking.")], "end_turn"))]);
    let h = r2.history().await;
    assert_eq!(h.len(), 5);
    assert_eq!(h[..4], s.messages[..]);
    let answer = &h[4]["content"][0];
    assert_eq!(answer["tool_use_id"], "t2");
    assert_eq!(answer["is_error"], true);
    let body: Value = serde_json::from_str(answer["content"].as_str().unwrap()).unwrap();
    assert_eq!(body["error"]["code"], "interrupted");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("the agent process stopped"),
        "{body}"
    );
    assert_eq!(r2.turn("go on").await, (2, TurnOutcome::Done));
    assert_eq!(llm2.requests()[0][..5], h[..]);
    let history = r2.history().await;
    r2.close().await;
    let s = store::load(&killed).unwrap();
    assert_eq!(s.messages, history);
    assert_eq!((s.turns, s.cut_turn, s.totals.requests), (2, None, 3));

    r.engine.cancel().unwrap();
    r.close().await;
}

/// The `messages` of the request body the Anthropic client would send, as bytes.
fn body_messages(messages: &[Value]) -> String {
    let client = AnthropicClient::new(AnthropicConfig::new("test-key", "claude-sonnet-5-5"))
        .expect("client");
    let body = client.build_body(&Request {
        system: "sys",
        tools: &[],
        messages,
    });
    serde_json::to_string(&body["messages"]).unwrap()
}

#[tokio::test]
async fn a_resumed_session_sends_the_prior_messages_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let (mut r, _llm) = new_session(&path, "s1", two_turns());
    r.turn("what is in shot.png?").await;
    r.turn("sure?").await;
    let before = r.history().await;
    r.close().await;

    // A new process: everything it knows comes from the journal.
    let loaded = store::load(&path).unwrap();
    let (mut r, llm) = resumed_session(
        &loaded,
        vec![Ok(reply(vec![text("Still a 1x1 image.")], "end_turn"))],
    );
    assert_eq!(r.engine.session(), "s1");
    assert_eq!(r.history().await, before);
    // The turn counter goes on where it stopped.
    assert_eq!(r.turn("and now?").await, (3, TurnOutcome::Done));
    assert!(r.seen.iter().all(|e| &*e.session == "s1"));

    let req = llm.requests()[0].clone();
    assert_eq!(req.len(), before.len() + 1);
    // Byte for byte: the body of the next request starts with the body of the old history.
    let old = body_messages(&before);
    let new = body_messages(&req);
    assert!(old.len() > 500 && old.ends_with(']'));
    assert_eq!(
        new.as_bytes()[..old.len() - 1],
        old.as_bytes()[..old.len() - 1]
    );
    assert!(new.contains("\"signature\":\"c2lnLTE=\""));
    assert!(new.contains("\"type\":\"redacted_thinking\""));
    assert_eq!(count_images(&req), 1);
    // What is new is one user message: the note that the sandbox is new, then the prompt.
    assert_eq!(
        req[before.len()],
        json!({"role": "user", "content": [text(RESUME_NOTE), text("and now?")]})
    );

    // The note comes once; usage totals continue from the stored ones.
    let history = r.history().await;
    r.close().await;
    let s = store::load(&path).unwrap();
    assert_eq!(s.messages, history);
    assert_eq!((s.turns, s.totals.requests), (3, 4));
    assert_eq!(s.totals.total().input_tokens, 400);
    let recs = records(&path);
    assert_eq!(
        types(&recs),
        [
            "session", "step", "step", "step", "turn", "step", "turn", "end", "step", "turn", "end"
        ]
    );
    assert_eq!(recs[8]["base"], before.len());
    assert_eq!(recs[8]["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rewrites_of_earlier_messages_rollbacks_and_resets_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Ok(two_turns().remove(0)),
        Ok(two_turns().remove(1)),
        // Turn 2: the API rejects the image; it is dropped from message 2 and the request
        // is sent again.
        Err(bad_request("messages.2: Could not process image")),
        Ok(reply(vec![text("Without the image, then.")], "end_turn")),
        // Turn 3: rejected outright, rolled back.
        Err(bad_request("messages.6: something is invalid")),
        // After the reset.
        Ok(reply(vec![text("Fresh.")], "end_turn")),
        Ok(reply(vec![text("Second.")], "end_turn")),
    ]));
    let mut cfg = EngineConfig::new(llm.clone(), executor(), "sys", Vec::new());
    cfg.store = Some(storage(&path, "s1"));
    cfg.preamble = vec!["<project_instructions>use pnpm</project_instructions>".into()];
    let mut r = Rig::start(cfg);

    r.turn("what is in shot.png?").await;
    assert_eq!(count_images(&store::load(&path).unwrap().messages), 1);

    assert_eq!(r.turn("sure?").await.1, TurnOutcome::Done);
    assert!(
        r.seen
            .iter()
            .any(|e| matches!(e.kind, EventKind::Notice(Notice::ImageRejected)))
    );
    let history = r.history().await;
    let s = store::load(&path).unwrap();
    assert_eq!(
        s.messages, history,
        "the edit of message 2 is in the journal"
    );
    assert_eq!(count_images(&s.messages), 0);
    // The thinking after the edited message went with it, the thinking before it stayed.
    assert_eq!(s.messages[1]["content"][0]["type"], "thinking");
    assert_eq!(s.messages[3]["content"][0]["type"], "text");

    let (turn, outcome) = r.turn("more").await;
    assert!(matches!(outcome, TurnOutcome::Failed(_)), "{outcome:?}");
    assert_eq!(turn, 3);
    let s = store::load(&path).unwrap();
    assert_eq!(s.messages, history, "a rolled-back turn leaves no message");
    assert_eq!(s.turns, 3);

    r.engine.reset().unwrap();
    r.until(|k| matches!(k, EventKind::HistoryReset)).await;
    assert!(store::load(&path).unwrap().messages.is_empty());
    r.turn("start over").await;
    r.turn("go on").await;
    let history = r.history().await;
    r.close().await;
    let s = store::load(&path).unwrap();
    assert_eq!(s.messages, history);
    assert_eq!(s.messages.len(), 4);
    assert_eq!(s.turns, 5);

    let recs = records(&path);
    assert_eq!(
        types(&recs),
        [
            "session", "step", "step", "step", "turn", "step", "turn", "turn", "reset", "step",
            "turn", "step", "turn", "end"
        ]
    );
    // Turn 2 rewrote from message 2 on: its step carries them again, with what it added.
    // Turn 3 was rolled back before it had an answer: no step, and a turn record that
    // changes nothing.
    assert_eq!(
        (
            &recs[5]["base"],
            recs[5]["messages"].as_array().unwrap().len()
        ),
        (&json!(2), 4)
    );
    assert_eq!(
        (
            &recs[7]["base"],
            recs[7]["messages"].as_array().unwrap().len()
        ),
        (&json!(6), 0)
    );
    assert_eq!(recs[7]["outcome"]["type"], "failed");
    assert_eq!(recs[9]["base"], 0);

    // The preamble opens a conversation (also after a reset) and nothing else; the system
    // prompt is the same bytes in every request.
    let pre = text("<project_instructions>use pnpm</project_instructions>");
    let reqs = llm.requests();
    assert_eq!(
        reqs[0][0]["content"],
        json!([pre, text("what is in shot.png?")])
    );
    assert_eq!(reqs[2][4]["content"], "sure?");
    assert_eq!(s.messages[0]["content"], json!([pre, text("start over")]));
    assert_eq!(s.messages[2]["content"], "go on");
    assert_eq!(reqs.len(), 7);
    assert!(llm.systems().iter().all(|s| s == "sys"));
}

// --- the `crab` session on core's fake backend --------------------------------------

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    sc: Sandcrab,
    backend: FakeBackend,
}

fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let t = root.join("templates/base");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        t.join("sandcrab.toml"),
        "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\
         [resources]\nvcpu = 1\nmemory_mb = 512\ndisk_mb = 2048\n",
    )
    .unwrap();
    let backend = FakeBackend::shared_kernel();
    let sc = Sandcrab::builder()
        .state_dir(root.join("state"))
        .templates_dir(root.join("templates"))
        .ready_timeout(Duration::from_secs(5))
        .backend(backend.clone())
        .build()
        .unwrap();
    Host {
        _dir: dir,
        root,
        sc,
        backend,
    }
}

impl Host {
    fn repo(&self, name: &str) -> PathBuf {
        let d = self.root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Run a one-shot session whose model answers once.
    async fn run(&self, opts: SessionOptions) -> (anyhow::Result<SessionReport>, Arc<ScriptedLlm>) {
        let llm = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
        let opts = SessionOptions {
            max_turns: 5,
            quiet: true,
            ..opts
        };
        let res = tokio::time::timeout(
            DEADLINE,
            run_session(&self.sc, llm.clone(), opts, &Interrupt::default()),
        )
        .await
        .expect("the session ends before the deadline");
        (res, llm)
    }
}

fn mount(host: &Path, guest: &str, mode: MountMode) -> HostMount {
    HostMount {
        host: host.to_owned(),
        guest: PathBuf::from(guest),
        mode,
    }
}

fn resume(id: &str, prompt: &str) -> SessionOptions {
    SessionOptions {
        resume: Some(ResumeTarget::Id(id.to_owned())),
        prompt: Some(prompt.to_owned()),
        ..SessionOptions::default()
    }
}

#[tokio::test]
async fn a_session_is_resumed_with_its_mounts_and_other_mounts_are_refused() {
    let h = host();
    let (app, lib, other) = (h.repo("app"), h.repo("lib"), h.repo("other"));
    let mounts = vec![
        mount(&app, "/work/app", MountMode::ReadWrite),
        mount(&lib, "/work/lib", MountMode::ReadOnly),
    ];
    let (first, _) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: mounts.clone(),
            dir: app.clone(),
            prompt: Some("first".into()),
            ..SessionOptions::default()
        })
        .await;
    let first = first.unwrap();
    let id = first.session_id.clone();
    let journal = first.journal.clone().expect("saved");
    let stored = store::load(&journal).unwrap();
    assert_eq!(stored.header.spec.dir, app);
    assert_eq!(stored.header.spec.template, "base");
    let specs = &stored.header.spec.mounts;
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].source, MountSource::Host { host: app.clone() });
    assert_eq!(
        (specs[0].guest.as_path(), specs[0].read_only),
        (Path::new("/work/app"), false)
    );
    assert_eq!(
        (specs[1].guest.as_path(), specs[1].read_only),
        (Path::new("/work/lib"), true)
    );

    // `--resume <id>` with no mount flags: template and mounts come from the session.
    let (second, llm) = h.run(resume(&id, "second")).await;
    let second = second.unwrap();
    assert_eq!(second.session_id, id);
    assert_ne!(second.sandbox_id, first.sandbox_id, "a new sandbox");
    let req = &llm.requests()[0];
    assert_eq!(req[..2], stored.messages[..]);
    assert_eq!(
        req[2]["content"],
        json!([text(RESUME_NOTE), text("second")])
    );
    let system = &llm.systems()[0];
    assert!(system.contains("/work/app  read-write"), "{system}");
    assert!(system.contains("/work/lib  READ-ONLY"), "{system}");
    assert!(system.contains("template `base`"), "{system}");
    assert!(
        second.usage_summary.starts_with("2 requests"),
        "{}",
        second.usage_summary
    );

    // `--continue`: by directory when no mounts are given, by mount set when they are.
    let (third, llm) = h
        .run(SessionOptions {
            resume: Some(ResumeTarget::Latest),
            dir: app.clone(),
            prompt: Some("third".into()),
            ..SessionOptions::default()
        })
        .await;
    assert_eq!(third.unwrap().session_id, id);
    assert_eq!(llm.requests()[0].len(), 5);
    let (fourth, _) = h
        .run(SessionOptions {
            resume: Some(ResumeTarget::Latest),
            host_mounts: mounts.iter().rev().cloned().collect(),
            dir: other.clone(),
            prompt: Some("fourth".into()),
            ..SessionOptions::default()
        })
        .await;
    assert_eq!(fourth.unwrap().session_id, id);
    for opts in [
        SessionOptions {
            dir: h.repo("elsewhere"),
            ..SessionOptions::default()
        },
        SessionOptions {
            host_mounts: vec![mounts[0].clone()],
            dir: app.clone(),
            ..SessionOptions::default()
        },
    ] {
        let (res, llm) = h
            .run(SessionOptions {
                resume: Some(ResumeTarget::Latest),
                prompt: Some("x".into()),
                ..opts
            })
            .await;
        let e = res.unwrap_err().to_string();
        assert!(e.starts_with("--continue: no stored session "), "{e}");
        assert!(llm.requests().is_empty());
    }
    assert_eq!(store::load(&journal).unwrap().turns, 4);

    // Mounts that differ from the stored ones are refused before anything is spawned ...
    let spawned = h.backend.events().len();
    let changed = SessionOptions {
        host_mounts: vec![
            mount(&app, "/work/app", MountMode::ReadWrite),
            // The same directory, now writable: a different mount.
            mount(&lib, "/work/lib", MountMode::ReadWrite),
        ],
        ..resume(&id, "fifth")
    };
    let (res, llm) = h.run(changed.clone()).await;
    let e = res.unwrap_err().to_string();
    assert!(
        e.contains(&format!("session {id} was started with other mounts")),
        "{e}"
    );
    assert!(
        e.contains(&format!("{} at /work/lib (ro)", lib.display())),
        "{e}"
    );
    assert!(
        e.contains(&format!("{} at /work/lib (rw)", lib.display())),
        "{e}"
    );
    assert!(e.contains("--override-mounts"), "{e}");
    assert!(llm.requests().is_empty());
    assert_eq!(h.backend.events().len(), spawned, "nothing was spawned");
    assert_eq!(
        store::load(&journal).unwrap().turns,
        4,
        "nothing was written"
    );

    // ... unless the flag says the new mounts are meant. The session then has them.
    let (res, llm) = h
        .run(SessionOptions {
            override_mounts: true,
            ..changed
        })
        .await;
    assert_eq!(res.unwrap().session_id, id);
    assert!(llm.systems()[0].contains("/work/lib  read-write"));
    let s = store::load(&journal).unwrap();
    assert_eq!(s.turns, 5);
    assert!(!s.spec.mounts[1].read_only);
    assert!(
        s.header.spec.mounts[1].read_only,
        "the header is not rewritten"
    );
    let listed = store::list(&store::sessions_dir(h.sc.state_dir())).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].id.as_str(), listed[0].turns), (id.as_str(), 5));
    assert_eq!(listed[0].spec, s.spec);
    let table = sandcrab_agent::session::format_sessions(&listed);
    assert!(table.starts_with(&id), "{table}");
    assert!(table.contains("5 turns  base"), "{table}");
    assert!(
        table.contains(&format!("    {} at /work/lib (rw)\n", lib.display())),
        "{table}"
    );

    // A mounted directory that is gone is an error that names it.
    std::fs::remove_dir_all(&lib).unwrap();
    let (res, llm) = h.run(resume(&id, "sixth")).await;
    let e = res.unwrap_err().to_string();
    assert!(
        e.contains(&format!(
            "session {id}: the directory mounted at /work/lib no longer exists: {}",
            lib.display()
        )),
        "{e}"
    );
    assert!(llm.requests().is_empty());

    // An unknown id, and an id that is not one.
    let (res, _) = h.run(resume("20260101-000000-abcdef", "x")).await;
    assert_eq!(
        res.unwrap_err().to_string(),
        "no stored session `20260101-000000-abcdef`"
    );
    let (res, _) = h.run(resume("../../etc/passwd", "x")).await;
    assert!(res.unwrap_err().to_string().contains("is not a session id"));
    assert!(h.sc.list_sandboxes().is_empty());
}

#[tokio::test]
async fn project_instruction_files_open_the_conversation_capped_and_marked() {
    let h = host();
    let (app, kit) = (h.repo("app"), h.repo("kit"));
    std::fs::write(app.join("AGENTS.md"), "Use pnpm, never npm.\n").unwrap();
    let big = format!("# Kit rules\n{}", "0123456789abcdef".repeat(4096));
    std::fs::write(kit.join("CLAUDE.md"), &big).unwrap();
    assert!(big.len() > MAX_FILE_BYTES);

    let (first, llm) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![
                mount(&app, "/work/app", MountMode::ReadWrite),
                mount(&kit, "/work/kit", MountMode::ReadOnly),
            ],
            prompt: Some("add a script".into()),
            ..SessionOptions::default()
        })
        .await;
    let first = first.unwrap();
    let req = &llm.requests()[0];
    let content = req[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1], text("add a script"));
    let pre = content[0]["text"].as_str().unwrap();
    assert!(
        pre.starts_with("<project_instructions>\n"),
        "{}",
        &pre[..80]
    );
    assert!(
        pre.contains("<file path=\"/work/app/AGENTS.md\">\nUse pnpm, never npm.\n</file>"),
        "{}",
        &pre[..400]
    );
    assert!(pre.contains("<file path=\"/work/kit/CLAUDE.md\">\n# Kit rules\n"));
    // The cap, and the note that says what was cut.
    let note = format!(
        "[truncated: the first {MAX_FILE_BYTES} of {} bytes of /work/kit/CLAUDE.md are shown; \
         read the rest with file_read if you need it]",
        big.len()
    );
    assert!(pre.contains(&note), "{}", &pre[pre.len() - 400..]);
    assert!(pre.len() < MAX_FILE_BYTES + 2048, "{}", pre.len());
    // Not in the system prompt: that one holds nothing of the project's files.
    let system = &llm.systems()[0];
    assert!(!system.contains("pnpm") && !system.contains("Kit rules"));

    // The files are a snapshot taken when the conversation starts: a resume replays the
    // stored message and does not read them again.
    std::fs::write(app.join("AGENTS.md"), "Use npm after all.\n").unwrap();
    let (second, llm) = h.run(resume(&first.session_id, "and a test")).await;
    second.unwrap();
    let req2 = &llm.requests()[0];
    assert_eq!(req2[0], req[0]);
    assert!(
        !serde_json::to_string(req2)
            .unwrap()
            .contains("npm after all")
    );
    assert_eq!(
        llm.systems()[0],
        *system,
        "the same system prompt after a resume"
    );
}

// ---- Stored session events (#70) ----

fn wire(evs: &[Event]) -> Vec<Value> {
    evs.iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect()
}

fn seqs(evs: &[Value]) -> Vec<u64> {
    evs.iter().map(|e| e["seq"].as_u64().unwrap()).collect()
}

/// Everything a reader gets, through its end, read on its own task.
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

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[tokio::test]
async fn events_are_stored_beside_the_journal_and_replay_from_any_seq() {
    use base64::Engine as _;
    let dir = tempfile::tempdir().unwrap();
    let sessions = store::sessions_dir(dir.path());
    let path = store::journal_path(&sessions, "s1");
    let events = store::events_path(&sessions, "s1");
    assert_eq!(events, store::events_path_for_journal(&path));
    assert_eq!(events.file_name().unwrap(), "s1.events");

    let (mut r, _llm) = new_session(&path, "s1", two_turns());
    r.until(|k| matches!(k, EventKind::Ready { .. })).await;
    assert!(!events.exists(), "no events file before the journal");
    r.turn("what is in shot.png?").await;
    // On disk by the time `TurnFinished` is delivered, from `seq` 1 (the events before the
    // turn were held until it began).
    assert_eq!(
        wire(&store::read_events(&events, 0).unwrap()),
        wire(&r.seen)
    );
    r.turn("sure?").await;
    let seen = r.close().await;
    let all = wire(&seen);
    assert_eq!(seqs(&all), (1..=all.len() as u64).collect::<Vec<_>>());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&events).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Replay from the start and from any `seq`.
    assert_eq!(wire(&store::read_events(&events, 0).unwrap()), all);
    for n in [1, 5, all.len() - 1, all.len()] {
        let from = wire(&store::read_events(&events, n as u64).unwrap());
        assert_eq!(from, all[n..], "after {n}");
    }
    assert_eq!(
        wire(&store::read_events_id(&sessions, "s1", 3).unwrap()),
        all[3..]
    );
    assert!(matches!(
        store::read_events_id(&sessions, "gone", 0),
        Err(store::StoreError::NotFound(_))
    ));
    assert!(matches!(
        store::read_events_id(&sessions, "../s1", 0),
        Err(store::StoreError::BadId(_))
    ));
    // The listing never reads the events file.
    let listed = store::list(&sessions).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "s1");

    // The image of `download` is in the journal; the event keeps what `output` says of it.
    let png = sandcrab_agent::media::fixtures::png(1, 1);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    assert!(std::fs::read_to_string(&path).unwrap().contains(&b64));
    let text = std::fs::read_to_string(&events).unwrap();
    assert!(!text.contains(&b64), "image bytes in the events file");
    let finished = all
        .iter()
        .find(|e| e["type"] == "tool_call_finished" && e["outcome"]["id"] == "t1")
        .unwrap();
    assert!(finished["outcome"].get("image").is_none());
    let live = seen
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCallFinished { outcome, .. } if outcome.id == "t1" => Some(outcome),
            _ => None,
        })
        .unwrap();
    assert!(live.image.is_some(), "live readers still get the image");
    assert_eq!(finished["outcome"]["output"], live.output);

    // A crash leaves an incomplete last line: it is not read. Nor is a complete last line
    // that does not parse. A broken line with more after it is damage.
    let whole = std::fs::read(&events).unwrap();
    append(&events, b"{\"session\":\"s1\",\"seq\":");
    assert_eq!(wire(&store::read_events(&events, 0).unwrap()), all);
    append(&events, b"\n");
    assert_eq!(wire(&store::read_events(&events, 2).unwrap()), all[2..]);
    append(&events, b"{\"seq\": 999}\n");
    let e = store::read_events(&events, 0).unwrap_err();
    assert!(
        matches!(e, store::StoreError::Corrupt { line, .. } if line == all.len() + 1),
        "{e}"
    );
    std::fs::write(&events, &whole).unwrap();

    // A session that never ran a turn leaves no events file (and no journal).
    let empty = store::journal_path(&sessions, "s2");
    let (r, _llm) = new_session(&empty, "s2", Vec::new());
    r.close().await;
    assert!(!store::events_path(&sessions, "s2").exists());
    assert!(!empty.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_continues_the_event_numbers_and_replays_every_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let events = store::events_path_for_journal(&path);
    let (mut r, _llm) = new_session(&path, "s1", vec![reply(vec![text("One.")], "end_turn")]);
    r.turn("one").await;
    let first = wire(&r.close().await);
    // The process died while writing an event: an incomplete line is left.
    append(&events, b"{\"session\":\"s1\",\"seq\":99,\"at_us\":");

    let s = store::load(&path).unwrap();
    let (mut r, _llm) = resumed_session(&s, vec![Ok(reply(vec![text("Two.")], "end_turn"))]);
    let ready = r.until(|k| matches!(k, EventKind::Ready { .. })).await;
    assert_eq!(ready.seq, first.len() as u64 + 1, "numbers go on");
    // The torn line was cut when the session took the file over.
    let bytes = std::fs::read(&events).unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    // Readers of the whole session, attached while it runs, from the start and from `n`.
    let n = 2;
    let (from_start, from_n) = (drain(r.engine.subscribe(0)), drain(r.engine.subscribe(n)));
    r.turn("two").await;
    let second = wire(&r.close().await);

    let all: Vec<Value> = first.iter().chain(&second).cloned().collect();
    assert_eq!(seqs(&all), (1..=all.len() as u64).collect::<Vec<_>>());
    let closed = all.iter().filter(|e| e["type"] == "closed").count();
    assert_eq!(
        closed, 2,
        "one `closed` per run; readers go on past the first"
    );
    assert_eq!(from_start.await.unwrap(), all);
    assert_eq!(from_n.await.unwrap(), all[n as usize..]);
    assert_eq!(wire(&store::read_events(&events, 0).unwrap()), all);

    // A session stored before its events were: numbering starts over, the file appears
    // with the next turn.
    std::fs::remove_file(&events).unwrap();
    assert!(
        store::read_events_id(dir.path(), "s1", 0)
            .unwrap()
            .is_empty()
    );
    let s = store::load(&path).unwrap();
    let (mut r, _llm) = resumed_session(&s, vec![Ok(reply(vec![text("Three.")], "end_turn"))]);
    assert_eq!(
        r.until(|k| matches!(k, EventKind::Ready { .. })).await.seq,
        1
    );
    r.turn("three").await;
    let third = wire(&r.close().await);
    assert_eq!(wire(&store::read_events(&events, 0).unwrap()), third);
}

/// The events file comes with the journal, under its lock: while the first turn waits for
/// the model there is neither (a process killed there leaves no events file that nothing
/// lists or resumes). A failed first turn is journaled, and its events are saved with it.
#[tokio::test]
async fn the_events_file_never_exists_without_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let new = |id: &str, llm: ScriptedLlm| {
        let mut cfg = EngineConfig::new(Arc::new(llm), executor(), "sys", Vec::new());
        cfg.session_id = id.to_owned();
        cfg.store = Some(storage(&store::journal_path(dir.path(), id), id));
        Rig::start(cfg)
    };

    let llm = ScriptedLlm::new(vec![reply(vec![text("One.")], "end_turn")])
        .with_delay(Duration::from_secs(1));
    let mut r = new("s1", llm);
    r.engine.prompt("one").unwrap();
    r.until(|k| matches!(k, EventKind::TurnStarted { .. }))
        .await;
    assert!(!store::journal_path(dir.path(), "s1").exists());
    assert!(
        !store::events_path(dir.path(), "s1").exists(),
        "events file before the journal"
    );
    r.until(|k| matches!(k, EventKind::TurnFinished { .. }))
        .await;
    let all = wire(&r.close().await);
    assert_eq!(
        wire(&store::read_events_id(dir.path(), "s1", 0).unwrap()),
        all,
        "from `seq` 1, the events held until the journal started included"
    );

    let mut r = new(
        "s2",
        ScriptedLlm::with_results(vec![Err(bad_request("invalid x-api-key"))]),
    );
    let (_, outcome) = r.turn("one").await;
    assert!(matches!(outcome, TurnOutcome::Failed(_)), "{outcome:?}");
    let all = wire(&r.close().await);
    assert!(store::journal_path(dir.path(), "s2").exists());
    assert_eq!(
        wire(&store::read_events_id(dir.path(), "s2", 0).unwrap()),
        all
    );

    // An events file with no journal is no session.
    std::fs::write(store::events_path(dir.path(), "s3"), b"").unwrap();
    assert!(matches!(
        store::read_events_id(dir.path(), "s3", 0),
        Err(store::StoreError::NotFound(_))
    ));
}

/// A model that streams `deltas` one-character text deltas, then answers with their text.
struct Chatty(usize);

impl sandcrab_agent::llm::LlmClient for Chatty {
    fn model(&self) -> &str {
        "chatty"
    }
    fn send(&self, _req: &Request<'_>) -> sandcrab_agent::llm::LlmStream {
        use sandcrab_agent::llm::{EventSink as _, LlmEvent};
        let deltas = self.0;
        sandcrab_agent::llm::LlmStream::spawn(move |mut tx| async move {
            tx.on_event(LlmEvent::RequestSent);
            tx.on_event(LlmEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            });
            for _ in 0..deltas {
                tx.on_event(LlmEvent::TextDelta("x".into()));
            }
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

/// A stored session keeps a bounded tail of its events in memory: a reader behind it (one
/// that did not read for a whole long turn, or attached late) gets the older events from
/// the file, and the same stream as everyone else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reader_far_behind_reads_older_events_back_from_disk() {
    use sandcrab_agent::engine::events::TAIL_EVENTS;
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let events = store::events_path_for_journal(&path);
    let mut cfg = EngineConfig::new(
        Arc::new(Chatty(3 * TAIL_EVENTS)),
        executor(),
        "sys",
        Vec::new(),
    );
    cfg.session_id = "s1".into();
    cfg.store = Some(storage(&path, "s1"));
    let mut r = Rig::start(cfg);
    // Attached at the start, read only once the session is over.
    let idle = r.engine.subscribe(0);
    r.turn("talk").await;
    let engine = r.engine.clone();
    let all = wire(&r.close().await);
    assert!(all.len() > 3 * TAIL_EVENTS);
    assert_eq!(drain(idle).await.unwrap(), all);
    let n = TAIL_EVENTS as u64 / 2;
    assert_eq!(drain(engine.subscribe(n)).await.unwrap(), all[n as usize..]);
    let mut stepwise = engine.subscribe(0);
    let mut got = Vec::new();
    while let Ok(ev) = stepwise.try_recv() {
        got.push(serde_json::to_value(&ev).unwrap());
    }
    assert_eq!(got, all);

    // What memory holds is a tail: with the file cut short, a reader from the start gets
    // the file's events, then only the tail (the gap is passed over, not waited on).
    let bytes = std::fs::read(&events).unwrap();
    let ten = bytes
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .nth(9)
        .unwrap()
        .0;
    std::fs::write(&events, &bytes[..=ten]).unwrap();
    let cut = drain(engine.subscribe(0)).await.unwrap();
    assert_eq!(cut[..10], all[..10]);
    let tail = cut.len() - 10;
    assert!(
        tail > 0 && tail <= TAIL_EVENTS,
        "{tail} events held in memory"
    );
    assert_eq!(cut[10..], all[all.len() - tail..]);
}

/// A session on an in-memory store, closed, then resumed through the same assembly path a
/// front end uses: `seq` goes on, and the store replays the history and events it wrote.
#[tokio::test]
async fn a_memory_session_resumes_through_the_same_assembly() {
    let store = Arc::new(MemorySessionStore::new());
    let id = "memory";
    let llm = Arc::new(ScriptedLlm::new(vec![reply(
        vec![text("One.")],
        "end_turn",
    )]));
    let mut cfg = EngineConfig::new(llm, executor(), "sys", Vec::new());
    cfg.session_id = id.into();
    cfg.store = Some(SessionStorage::create(store.clone(), header(id)).unwrap());
    let mut r = Rig::start(cfg);
    assert_eq!(r.turn("one").await, (1, TurnOutcome::Done));
    let first = wire(&r.close().await);

    // The store holds the session: lock and read it, and continue it in a new engine.
    let (loaded, storage) = SessionStorage::resume_locked(store.clone(), id).unwrap();
    assert_eq!(loaded.turns, 1);
    let llm = Arc::new(ScriptedLlm::new(vec![reply(
        vec![text("Two.")],
        "end_turn",
    )]));
    let mut cfg = EngineConfig::new(llm, executor(), "sys", Vec::new());
    cfg.session_id = id.into();
    cfg.history = loaded.messages;
    cfg.usage = loaded.totals;
    cfg.turns = loaded.turns;
    cfg.store = Some(storage);
    cfg.prompt_notes = vec![RESUME_NOTE.to_owned()];
    let mut r = Rig::start(cfg);
    assert_eq!(r.turn("two").await, (2, TurnOutcome::Done));
    let history = r.history().await;
    let second = wire(&r.close().await);

    // The resumed run continues the numbering of the first.
    let last = first.last().unwrap()["seq"].as_u64().unwrap();
    assert_eq!(second[0]["type"], "ready");
    assert_eq!(second[0]["seq"].as_u64().unwrap(), last + 1);

    // The store replays both turns and exactly the events the two runs delivered.
    let loaded = store.load(id).unwrap();
    assert_eq!(loaded.turns, 2);
    assert_eq!(loaded.messages, history);
    let stored = wire(&store.read_events(id, 0).unwrap());
    assert_eq!(stored.len(), first.len() + second.len());
    assert_eq!(stored[..first.len()], first[..]);
    assert_eq!(stored[first.len()..], second[..]);
}

/// Events that cannot be written are said once, in the stream, and the session goes on
/// with them in memory. A resume that finds a complete line it cannot read does not cut
/// it: it says so, writes nothing, and still numbers after the last event it could read.
#[tokio::test]
async fn events_that_cannot_be_saved_are_reported_and_kept_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "s1");
    let events = store::events_path_for_journal(&path);
    std::fs::create_dir_all(&events).unwrap();
    let (mut r, _llm) = new_session(
        &path,
        "s1",
        vec![
            reply(vec![text("One.")], "end_turn"),
            reply(vec![text("Two.")], "end_turn"),
        ],
    );
    assert_eq!(r.turn("one").await, (1, TurnOutcome::Done));
    assert_eq!(r.turn("two").await, (2, TurnOutcome::Done));
    let seen = wire(&r.close().await);
    assert_eq!(seqs(&seen), (1..=seen.len() as u64).collect::<Vec<_>>());
    let errors: Vec<&Value> = seen.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errors.len(), 1, "said once: {errors:?}");
    let message = errors[0]["message"].as_str().unwrap();
    assert!(message.contains("events are no longer saved"), "{message}");
    // Inside the first turn, when its journal started (the file is opened then).
    let at = seen.iter().position(|e| e["type"] == "error").unwrap();
    let started = seen
        .iter()
        .position(|e| e["type"] == "turn_started")
        .unwrap();
    let finished = seen
        .iter()
        .position(|e| e["type"] == "turn_finished")
        .unwrap();
    assert!(
        started < at && at < finished,
        "{at} not in {started}..{finished}"
    );
    std::fs::remove_dir(&events).unwrap();

    // A stored file whose last line is complete but not understood (a newer version).
    let (mut r, _llm) = new_session(
        &store::journal_path(dir.path(), "s2"),
        "s2",
        vec![reply(vec![text("One.")], "end_turn")],
    );
    r.turn("one").await;
    let first = r.close().await.len() as u64;
    let events = store::events_path(dir.path(), "s2");
    append(&events, b"{\"seq\":\"next\"}\n");
    let stored = std::fs::read(&events).unwrap();
    let s = store::load(&store::journal_path(dir.path(), "s2")).unwrap();
    let (mut r, _llm) = resumed_session(&s, vec![Ok(reply(vec![text("Two.")], "end_turn"))]);
    assert_eq!(r.turn("two").await, (2, TurnOutcome::Done));
    let second = wire(&r.close().await);
    assert_eq!(second[0]["seq"], first + 1);
    assert_eq!(second[1]["type"], "error");
    let message = second[1]["message"].as_str().unwrap();
    assert!(
        message.contains("events are not saved") && message.contains("line"),
        "{message}"
    );
    assert_eq!(
        std::fs::read(&events).unwrap(),
        stored,
        "nothing cut, nothing added"
    );
}

#[test]
fn sessions_cli_lists_titles_clears_and_deletes() {
    let state = tempfile::tempdir().unwrap();
    let dir = store::sessions_dir(state.path());
    let path = store::journal_path(&dir, "s1");
    let mut writer = SessionStorage::create(file_store(&path), header("s1")).unwrap();
    writer
        .journal_mut()
        .append(&store::Record::Reset {
            ts: store::now_ts(),
        })
        .unwrap();
    let events = store::events_path(&dir, "s1");
    std::fs::write(&events, b"event").unwrap();

    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_crab"))
            .env_clear()
            .arg("--state-dir")
            .arg(state.path())
            .arg("sessions")
            .args(args)
            .output()
            .unwrap()
    };
    let good = |args: &[&str]| {
        let out = run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(good(&[]).contains("s1"));
    assert_eq!(good(&[]), good(&["list"]));
    for args in [
        &["title", "s1"][..],
        &["title", "s1", "conflict", "--clear"][..],
    ] {
        assert_eq!(run(args).status.code(), Some(2));
    }
    for args in [&["title", "s1", "locked"][..], &["delete", "s1"][..]] {
        let out = run(args);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("in use"));
    }
    drop(writer);

    good(&["title", "s1", "  A useful title  "]);
    assert!(good(&["list"]).contains("A useful title"));
    assert_eq!(
        store::load(&path).unwrap().title.as_deref(),
        Some("A useful title")
    );
    good(&["title", "s1", "--clear"]);
    assert!(!good(&[]).contains("A useful title"));
    assert!(good(&["delete", "s1"]).contains("deleted session s1"));
    assert!(!path.exists());
    assert!(!events.exists());
    assert!(!store::meta_path(&dir, "s1").exists());
    let missing = run(&["delete", "s1"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no stored session"));
}

#[tokio::test]
async fn a_live_session_can_be_titled_while_a_tool_waits() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "live");
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("c1", "lookup", json!({}))], "tool_use"),
        reply(vec![text("done")], "end_turn"),
    ]));
    let mut cfg = EngineConfig::new(llm, executor(), "sys", Vec::new());
    cfg.session_id = "live".into();
    cfg.store = Some(storage(&path, "live"));
    cfg.caller_tools.insert("lookup".into());
    let mut rig = Rig::start(cfg);
    let engine = rig.engine.clone();

    let summary = engine.set_title(Some("Before the turn")).await.unwrap();
    assert_eq!(summary.turns, 0);
    assert_eq!(summary.title.as_deref(), Some("Before the turn"));
    assert!(matches!(
        store::delete(dir.path(), "live"),
        Err(store::StoreError::Locked { .. })
    ));
    rig.engine.prompt("look it up").unwrap();
    rig.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;

    // The title request is queued before a rejected Continue. The latter's error proves the
    // engine has processed the queue while the model still waits for our tool result.
    let summary = tokio::select! {
        biased;
        title = engine.set_title(Some("During the turn")) => title.unwrap(),
        () = async {
            engine.continue_turn().unwrap();
            while let Some(event) = rig.events.recv().await {
                if matches!(event.kind, EventKind::Error { .. }) {
                    break;
                }
            }
        } => panic!("the running turn did not answer the title request"),
    };
    assert_eq!(summary.turns, 1);
    assert_eq!(summary.title.as_deref(), Some("During the turn"));
    assert_eq!(store::summarize_id(dir.path(), "live").unwrap(), summary);

    rig.engine
        .submit_tool_result("c1", json!("found"), false)
        .unwrap();
    rig.until(|k| matches!(k, EventKind::TurnFinished { .. }))
        .await;
    rig.close().await;
    assert_eq!(store::load(&path).unwrap().title, summary.title);
    store::delete(dir.path(), "live").unwrap();
    assert!(store::list(dir.path()).unwrap().is_empty());
}

/// A running session without a journal is not "not found": it says it is not saved.
#[tokio::test]
async fn titling_a_live_session_that_is_not_saved_says_so() {
    let llm = Arc::new(ScriptedLlm::new(Vec::new()));
    let mut cfg = EngineConfig::new(llm, executor(), "sys", Vec::new());
    cfg.session_id = "unsaved".into();
    let mut rig = Rig::start(cfg);
    rig.until(|k| matches!(k, EventKind::Ready { .. })).await;
    let e = rig.engine.set_title(Some("A title")).await.unwrap_err();
    let message = e.to_string();
    assert_eq!(message, "session `unsaved` is not being saved");
    let engine::SetTitleError::Store(store::StoreError::NotSaved(id)) = e else {
        panic!("{message}");
    };
    assert_eq!(id, "unsaved");
    rig.close().await;
}

// ---- Skills on demand (#38) ----

fn put_skill(root: &Path, name: &str, description: &str) {
    let d = root.join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nBODY\n"),
    )
    .unwrap();
}

fn text_blocks(m: &Value) -> Vec<String> {
    m["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn project_and_user_skills_are_indexed_and_the_user_directory_is_mounted_read_only() {
    let h = host();
    let app = h.repo("app");
    put_skill(&app.join(".agents/skills"), "lint", "Tidy the code.");
    let user = h.root.join("state/agent/skills");
    put_skill(&user, "notes", "Take notes.");
    // A skill both have: the project's wins.
    put_skill(&user, "lint", "The user's lint.");

    let opts = |prompt: &str| SessionOptions {
        template: "base".into(),
        host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
        dir: app.clone(),
        prompt: Some(prompt.into()),
        ..SessionOptions::default()
    };
    let (first, llm) = h.run(opts("go")).await;
    let first = first.unwrap();
    let blocks = text_blocks(&llm.requests()[0][0]);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    let index = &blocks[0];
    assert!(index.starts_with("<available_skills>\n") && index.ends_with("</available_skills>"));
    assert!(index.contains("- lint (/work/app/.agents/skills/lint/SKILL.md): Tidy the code."));
    assert!(
        index.contains("- notes (/sandcrab/skills/notes/SKILL.md): Take notes."),
        "{index}"
    );
    assert!(!index.contains("The user's lint") && !index.contains("BODY"));
    assert!(!llm.systems()[0].contains("available_skills"));
    // The user directory is mounted read-only, and is not part of the system prompt's mounts.
    let spec = h.backend.last_spec().unwrap();
    let skills = spec
        .mounts
        .iter()
        .find(|m| m.guest_path == Path::new("/sandcrab/skills"))
        .expect("the user skills are mounted");
    assert_eq!(skills.mode, MountMode::ReadOnly);
    assert!(!llm.systems()[0].contains("/sandcrab/skills"));
    // What it holds is a copy of the user's directory, not the directory (that lies in the
    // state root, which no mount may overlap).
    let copy =
        h.sc.workspaces()
            .read_file(
                WorkspaceRef::parse(&skills.workspace_name),
                "notes/SKILL.md",
            )
            .unwrap();
    assert!(String::from_utf8(copy).unwrap().contains("Take notes."));
    // The stored mounts are the session's own, so `--resume` matching does not see it.
    let stored = store::load(first.journal.as_ref().unwrap()).unwrap();
    assert_eq!(stored.header.spec.mounts.len(), 1);

    // Same skills on a resume: nothing is added. A new user skill: one update, and the
    // stored session is still found under the same mounts.
    let resume_opts = |prompt: &str| SessionOptions {
        host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
        ..resume(&first.session_id, prompt)
    };
    let (r, llm) = h.run(resume_opts("again")).await;
    r.unwrap();
    let blocks = text_blocks(llm.requests()[0].last().unwrap());
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks[0].starts_with("[This session was resumed"));
    put_skill(&user, "audit", "Check licences.");
    let (r, llm) = h.run(resume_opts("third")).await;
    r.unwrap();
    let blocks = text_blocks(llm.requests()[0].last().unwrap());
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert!(blocks[1].starts_with("<skills_updated>"));
    assert!(blocks[1].contains("/sandcrab/skills/audit/SKILL.md"));
}

#[tokio::test]
async fn without_user_skills_nothing_is_mounted_and_a_taken_path_is_left_alone() {
    let h = host();
    let app = h.repo("app");
    let (res, llm) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    res.unwrap();
    assert_eq!(llm.requests()[0][0]["content"], json!("go"));
    assert!(
        h.backend
            .last_spec()
            .unwrap()
            .mounts
            .iter()
            .all(|m| m.guest_path != Path::new("/sandcrab/skills"))
    );

    // The user has skills, but a mount of the session sits on `/sandcrab/skills`: they are
    // not offered (the paths would lead somewhere else).
    put_skill(&h.root.join("state/agent/skills"), "notes", "Take notes.");
    let other = h.repo("other");
    let (res, llm) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![mount(&other, "/sandcrab/skills", MountMode::ReadOnly)],
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    res.unwrap();
    assert_eq!(llm.requests()[0][0]["content"], json!("go"));
}

#[tokio::test]
async fn host_owned_skills_are_not_discovered_in_the_cli_session() {
    let h = host();
    let app = h.repo("app");
    put_skill(&app.join(".agents/skills"), "lint", "Tidy the code.");
    put_skill(&h.root.join("state/agent/skills"), "notes", "Take notes.");
    let (res, llm) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
            host_owned: sandcrab_agent::host_mode::HostOwned::parse_names(["skills"]).unwrap(),
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    res.unwrap();
    assert_eq!(llm.requests()[0][0]["content"], json!("go"));
    assert!(
        h.backend
            .last_spec()
            .unwrap()
            .mounts
            .iter()
            .all(|m| m.guest_path != Path::new("/sandcrab/skills"))
    );
}

#[tokio::test]
async fn a_resume_with_host_owned_skills_adds_no_skill_block() {
    let h = host();
    let app = h.repo("app");
    put_skill(&app.join(".agents/skills"), "lint", "Tidy the code.");
    let mounts = vec![mount(&app, "/work/app", MountMode::ReadWrite)];
    let (first, _) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: mounts.clone(),
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    let first = first.unwrap();
    let (res, llm) = h
        .run(SessionOptions {
            host_mounts: mounts,
            host_owned: sandcrab_agent::host_mode::HostOwned::parse_names(["skills"]).unwrap(),
            ..resume(&first.session_id, "again")
        })
        .await;
    res.unwrap();
    let blocks = text_blocks(llm.requests()[0].last().unwrap());
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks[0].starts_with("[This session was resumed"));
}

/// A host-owned session creates no journal, no events and no summary: there is nothing
/// stored to resume, and no journal path to report.
#[tokio::test]
async fn host_owned_sessions_leave_no_session_files() {
    let h = host();
    let app = h.repo("app");
    let (res, _) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
            dir: app,
            host_owned: sandcrab_agent::host_mode::HostOwned::parse_names(["sessions"]).unwrap(),
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    let report = res.unwrap();
    assert_eq!(report.journal, None);
    let dir = store::sessions_dir(h.sc.state_dir());
    assert!(
        !dir.exists() || store::list(&dir).unwrap().is_empty(),
        "a host-owned session stores nothing"
    );
    assert!(!store::journal_path(&dir, &report.session_id).exists());
    assert!(!store::events_path(&dir, &report.session_id).exists());
    assert!(!store::meta_path(&dir, &report.session_id).exists());
}

#[tokio::test]
async fn a_user_skill_left_out_of_the_copy_is_not_in_the_index() {
    let h = host();
    let app = h.repo("app");
    let user = h.root.join("state/agent/skills");
    // 600 small files in the first skill use up the copy's file limit; `zz` sorts after.
    put_skill(&user, "aa", "Fits.");
    for i in 0..600 {
        std::fs::write(user.join("aa").join(format!("f{i:04}.txt")), "x").unwrap();
    }
    put_skill(&user, "zz", "Does not fit.");
    let (res, llm) = h
        .run(SessionOptions {
            template: "base".into(),
            host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
            prompt: Some("go".into()),
            ..SessionOptions::default()
        })
        .await;
    res.unwrap();
    let index = &text_blocks(&llm.requests()[0][0])[0];
    assert!(
        index.contains("- aa (/sandcrab/skills/aa/SKILL.md)"),
        "{index}"
    );
    assert!(!index.contains("zz"), "{index}");
}

#[tokio::test]
async fn reusing_a_skills_copy_counts_as_using_it() {
    let h = host();
    let app = h.repo("app");
    put_skill(&h.root.join("state/agent/skills"), "notes", "Take notes.");
    let opts = || SessionOptions {
        template: "base".into(),
        host_mounts: vec![mount(&app, "/work/app", MountMode::ReadWrite)],
        prompt: Some("go".into()),
        ..SessionOptions::default()
    };
    h.run(opts()).await.0.unwrap();
    let ws = h.sc.workspaces();
    let copy = |ws: &sandcrab_sdk::WorkspaceClient| {
        ws.list()
            .unwrap()
            .into_iter()
            .find(|w| w.name.starts_with("skills-"))
            .unwrap()
    };
    let before = copy(&ws).updated_at;
    std::thread::sleep(Duration::from_millis(20));
    h.run(opts()).await.0.unwrap();
    assert!(
        copy(&ws).updated_at > before,
        "a reused copy keeps its old time"
    );
}

/// A steered message is a user message like any other: in the journal, in the conversation
/// a resumed session sends, and in what a client is shown of it.
#[tokio::test]
async fn a_steered_message_is_stored_and_replayed_as_a_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = store::journal_path(dir.path(), "steered");
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(vec![tool_use("c1", "ask", json!({}))], "tool_use"),
        reply(vec![text("done")], "end_turn"),
    ]));
    let mut cfg = EngineConfig::new(llm, executor(), "sys", Vec::new());
    cfg.session_id = "steered".into();
    cfg.store = Some(storage(&path, "steered"));
    cfg.caller_tools.insert("ask".into());
    let mut rig = Rig::start(cfg);
    rig.engine.prompt("go").unwrap();
    rig.until(|k| matches!(k, EventKind::ToolCallWaiting { .. }))
        .await;
    let (steered, ()) = tokio::join!(biased; rig.engine.steer("use the other file"), async {
        rig.engine
            .submit_tool_result("c1", json!("yes"), false)
            .unwrap();
    });
    assert_eq!(steered, Ok(engine::Steered::Taken));
    rig.until(|k| matches!(k, EventKind::TurnFinished { .. }))
        .await;
    let history = rig.history().await;
    rig.close().await;

    let steer = json!({"role": "user", "content": "use the other file"});
    assert_eq!(history[3], steer);
    let loaded = store::load(&path).unwrap();
    assert_eq!(loaded.messages, history);

    let shown: Vec<Value> = sandcrab_agent::acp::map::replay(
        &loaded.messages,
        "/w",
        &sandcrab_agent::acp::map::McpNames::default(),
        &|_| false,
    )
    .into_iter()
    .filter(|u| u["sessionUpdate"] == "user_message_chunk")
    .map(|u| u["content"]["text"].clone())
    .collect();
    assert_eq!(shown, ["go", "use the other file"]);

    let (loaded, stored) = SessionStorage::resume_locked(file_store(&path), "steered").unwrap();
    let llm = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let mut cfg = EngineConfig::new(llm.clone(), executor(), "sys", Vec::new());
    cfg.session_id = "steered".into();
    cfg.history = loaded.messages;
    cfg.turns = loaded.turns;
    cfg.store = Some(stored);
    let mut rig = Rig::start(cfg);
    rig.turn("next").await;
    assert_eq!(llm.requests()[0][..5], history);
    rig.close().await;
}
